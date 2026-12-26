//! ewe (/juː/) 跨端宿主统一入口：
//! - 非 Release（debug）构建在检测到仓库 `defaults/` 时默认开启 `--dev-defaults`（配置直读仓库源码，数据/状态隔离到 `target/ewe-dev/`，缓存复用 XDG `cache_dir` 保留 `nsh-web` 运行时，且保持 Sheepcote Bridge 开启）
//! - Release 构建默认遵循 XDG Base Directory 规范，不开启 DevTools
//! - `ewe [--dev-defaults | --no-dev-defaults] [--mock] [--xdg] [--devtools] [--defaults-dir ./defaults] [--config-dir <dir>] [--data-dir <dir>] [--state-dir <dir>] [--cache-dir <dir>] [--cloud-url wss://...] [--web-addr 127.0.0.1:8080] [--web-token <tok>] [--web-dir ./assets/web]`
//!   启动桌面宿主，并可同时在进程内开启 Web 服务；桌面 DevTools 的无头预览/验证按需拉起独立 `_dev-preview` 子进程，平时不占 Web 端口
//! - `ewe web [--addr 127.0.0.1:8080] [--dev-defaults | --no-dev-defaults] [--mock] [--xdg] [--devtools] ...`
//!   以纯 Web 服务模式运行
//! - `ewe web build-runtime [--out-dir <dir>] [--debug]`
//!   CI 发布打包专用入口：显式输出 `nsh.wasm.gz` 与官方浏览器 JS 到指定目录（如 `--out-dir ./assets/web/nsh`）

#[cfg(any(feature = "web", feature = "desktop"))]
mod dev;
mod memory_cli;
mod orchestrator_mcp;

use anyhow::{Context, Result};
use ewe::bootstrap::AppContext;
use ewe_shell::paths::EwePaths;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    let mut last = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        if arg == flag {
            if let Some(val) = args.get(i + 1) {
                last = Some(val.clone());
                i += 2;
                continue;
            }
        } else if let Some(val) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            last = Some(val.to_string());
        }
        i += 1;
    }
    last
}

fn is_valid_defaults_tree(dir: &Path) -> bool {
    dir.join("layouts/main.json").is_file()
        && dir.join("frame").is_dir()
        && (dir.join("extensions").is_dir() || dir.join("mods").is_dir())
}

fn detect_target_dev_root(
    current_exe: Option<&Path>,
    env_target_dir: Option<&Path>,
    shipped_dir: &Path,
) -> Option<PathBuf> {
    if let Some(dir) = env_target_dir.filter(|p| !p.as_os_str().is_empty()) {
        return Some(dir.join("ewe-dev"));
    }
    if let Some(exe) = current_exe {
        for ancestor in exe.ancestors().skip(1).take(4) {
            if ancestor.file_name().and_then(|s| s.to_str()) == Some("target") {
                return Some(ancestor.join("ewe-dev"));
            }
        }
    }
    if let Ok(canonical) = shipped_dir.canonicalize()
        && let Some(workspace) = canonical.parent()
        && workspace.join("Cargo.toml").is_file()
    {
        return Some(workspace.join("target").join("ewe-dev"));
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
struct LaunchPlan {
    shipped_dir: PathBuf,
    paths: EwePaths,
    dev_defaults: bool,
    devtools: bool,
    devtools_suppressed_non_loopback: bool,
    mock: bool,
    use_mock_scratch: bool,
}

fn resolve_launch_plan(
    args: &[String],
    is_debug: bool,
    current_exe: Option<&Path>,
    env_target_dir: Option<&Path>,
    xdg: EwePaths,
) -> Result<LaunchPlan> {
    let is_build_runtime = args.first().is_some_and(|s| s == "web")
        && args.get(1).is_some_and(|s| s == "build-runtime");
    let explicit_dev_defaults = args.iter().any(|a| a == "--dev-defaults");
    let no_dev_defaults = args.iter().any(|a| a == "--no-dev-defaults");
    let explicit_devtools = args.iter().any(|a| a == "--devtools");
    let use_xdg = args.iter().any(|a| a == "--xdg");
    let mock = args.iter().any(|a| a == "--mock");

    anyhow::ensure!(
        !(explicit_dev_defaults && no_dev_defaults),
        "--dev-defaults 与 --no-dev-defaults 不能同时指定"
    );

    let shipped_dir = arg_value(args, "--defaults-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./defaults"));
    let cli_config_dir = arg_value(args, "--config-dir").map(PathBuf::from);
    let cli_data_dir = arg_value(args, "--data-dir").map(PathBuf::from);
    let cli_state_dir = arg_value(args, "--state-dir").map(PathBuf::from);
    let cli_cache_dir = arg_value(args, "--cache-dir").map(PathBuf::from);
    let has_cloud =
        arg_value(args, "--cloud-url").is_some() || arg_value(args, "--hub-url").is_some();

    if explicit_dev_defaults {
        anyhow::ensure!(
            !is_build_runtime,
            "--dev-defaults 不能与 web build-runtime 同时使用"
        );
        anyhow::ensure!(
            cli_config_dir.is_none(),
            "--dev-defaults 直接使用 --defaults-dir 作为只读配置目录，不能同时指定 --config-dir"
        );
    }
    if mock {
        anyhow::ensure!(
            !has_cloud,
            "--mock 离线示例模式不接受 --cloud-url/--hub-url"
        );
    }

    let dev_defaults = if is_build_runtime {
        false
    } else if explicit_dev_defaults {
        true
    } else if no_dev_defaults || use_xdg || cli_config_dir.is_some() {
        false
    } else {
        is_debug && is_valid_defaults_tree(&shipped_dir)
    };

    let use_mock_scratch = mock && cli_data_dir.is_none() && cli_state_dir.is_none();
    let dev_root = (is_debug && !use_xdg)
        .then(|| detect_target_dev_root(current_exe, env_target_dir, &shipped_dir))
        .flatten();
    let want_devtools = if is_build_runtime {
        if explicit_devtools {
            anyhow::bail!("DevTools 仅支持 ewe --devtools 或 ewe web --devtools");
        }
        false
    } else {
        dev_defaults || explicit_devtools
    };

    let mut devtools = want_devtools;
    let mut devtools_suppressed_non_loopback = false;
    if devtools {
        anyhow::ensure!(
            cfg!(any(feature = "web", feature = "desktop")),
            "DevTools 仅支持 ewe --devtools 或 ewe web --devtools"
        );
        if let Some(raw) = arg_value(args, "--addr").or_else(|| arg_value(args, "--web-addr")) {
            let parsed = raw.parse::<SocketAddr>()?;
            if !parsed.ip().is_loopback() {
                if explicit_devtools {
                    anyhow::bail!("DevTools 仅支持 loopback 地址");
                }
                devtools = false;
                devtools_suppressed_non_loopback = true;
            }
        }
    }

    // 非 Release 构建默认把配置/数据/状态隔离到 `<target>/ewe-dev/`，cache 复用 XDG 以保留 nsh-web 编译缓存
    let mut paths = if let Some(dev_root) = dev_root {
        EwePaths {
            config_dir: dev_root.join("config"),
            data_dir: dev_root.join("data"),
            state_dir: dev_root.join("state"),
            cache_dir: xdg.cache_dir,
        }
    } else {
        xdg
    };

    if let Some(dir) = cli_config_dir {
        paths.config_dir = dir;
    }
    if let Some(dir) = cli_data_dir.clone() {
        paths.data_dir = dir;
    }
    if let Some(dir) = cli_state_dir.clone() {
        paths.state_dir = dir;
    }
    if let Some(dir) = cli_cache_dir {
        paths.cache_dir = dir;
    }

    Ok(LaunchPlan {
        shipped_dir,
        paths,
        dev_defaults,
        devtools,
        devtools_suppressed_non_loopback,
        mock,
        use_mock_scratch,
    })
}

async fn wait_shutdown_signal() {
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

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|s| s == "_run-worker") {
        #[cfg(feature = "bridge-sheepcote")]
        {
            env_logger::Builder::from_env(
                env_logger::Env::default().default_filter_or("info,tracing::span=warn"),
            )
            .init();
            let rt = tokio::runtime::Runtime::new()?;
            return rt.block_on(async move {
                let (sd_tx, sd_rx) = tokio::sync::watch::channel(false);
                tokio::spawn(async move {
                    wait_shutdown_signal().await;
                    let _ = sd_tx.send(true);
                });
                ewe_bridges::sheepcote::run_embedded_worker_cli(&args[1..], sd_rx).await
            });
        }
        #[cfg(not(feature = "bridge-sheepcote"))]
        anyhow::bail!("当前构建未启用 `bridge-sheepcote` feature");
    }
    if args.first().is_some_and(|s| s == "_run-holder") {
        #[cfg(feature = "bridge-sheepcote")]
        {
            env_logger::Builder::from_env(
                env_logger::Env::default().default_filter_or("info,tracing::span=warn"),
            )
            .init();
            let rt = tokio::runtime::Runtime::new()?;
            return rt.block_on(async move {
                let (sd_tx, sd_rx) = tokio::sync::watch::channel(false);
                tokio::spawn(async move {
                    wait_shutdown_signal().await;
                    let _ = sd_tx.send(true);
                });
                ewe_bridges::sheepcote::run_embedded_holder_cli(&args[1..], sd_rx).await
            });
        }
        #[cfg(not(feature = "bridge-sheepcote"))]
        anyhow::bail!("当前构建未启用 `bridge-sheepcote` feature");
    }
    if args.first().is_some_and(|s| s == "_dev-preview") {
        #[cfg(any(feature = "web", feature = "desktop"))]
        {
            let rt = tokio::runtime::Runtime::new()?;
            return rt.block_on(ewe_devtools::preview_worker::run_worker_cli(&args[1..]));
        }
        #[cfg(not(any(feature = "web", feature = "desktop")))]
        anyhow::bail!("当前构建未启用 DevTools 预览子进程支持");
    }
    if args.first().is_some_and(|s| s == "_trusted-ui") {
        #[cfg(feature = "desktop")]
        {
            return ewe::desktop::trusted_ui::run_subprocess(&args[1..]);
        }
        #[cfg(not(feature = "desktop"))]
        anyhow::bail!("当前构建未启用 `desktop` feature，不支持 _trusted-ui 子进程");
    }
    if args.first().is_some_and(|s| s == "_handoff") {
        env_logger::Builder::from_env(
            env_logger::Env::default().default_filter_or("info,tracing::span=warn"),
        )
        .init();
        return ewe::handoff::run_handoff_cli(&args[1..]);
    }
    if args.first().is_some_and(|s| s == "memory") {
        let sub_args = &args[1..];
        let state_dir = if let Some(dir) = arg_value(sub_args, "--state-dir") {
            PathBuf::from(dir)
        } else if cfg!(debug_assertions) && !sub_args.iter().any(|a| a == "--xdg") {
            let current_exe = std::env::current_exe().ok();
            let env_target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
            let shipped_dir = arg_value(sub_args, "--defaults-dir")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("./defaults"));
            detect_target_dev_root(
                current_exe.as_deref(),
                env_target_dir.as_deref(),
                &shipped_dir,
            )
            .map(|r| r.join("state"))
            .unwrap_or_else(|| EwePaths::resolve().state_dir)
        } else {
            EwePaths::resolve().state_dir
        };
        std::process::exit(memory_cli::run(&state_dir, sub_args));
    }
    if args.first().is_some_and(|s| s == "orchestrator")
        && args.get(1).is_some_and(|s| s == "mcp")
    {
        std::process::exit(orchestrator_mcp::run(&args[2..]));
    }
    if args.first().is_some_and(|s| s == "dev") {
        #[cfg(any(feature = "web", feature = "desktop"))]
        std::process::exit(dev::run(&args[1..]));
        #[cfg(not(any(feature = "web", feature = "desktop")))]
        {
            println!(r#"{{"error":{{"kind":"unsupported"}}}}"#);
            std::process::exit(2);
        }
    }

    let current_exe = std::env::current_exe().ok();
    let env_target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    let mut plan = resolve_launch_plan(
        &args,
        cfg!(debug_assertions),
        current_exe.as_deref(),
        env_target_dir.as_deref(),
        EwePaths::resolve(),
    )?;

    if args
        .first()
        .is_some_and(|arg| arg.starts_with("--internal-"))
    {
        anyhow::bail!("ewe 不再提供内部守护进程入口，请使用 sheepcote supervisor start");
    }
    if args
        .iter()
        .any(|arg| arg == "--worker-state-dir" || arg.starts_with("--worker-state-dir="))
    {
        anyhow::bail!(
            "Worker 已由 Sheepcote Supervisor 管理，请在 sheepcote.toml 的 [worker] 中设置 state_dir"
        );
    }

    let mut log_builder = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,rolldown=warn,tracing::span=warn"),
    );
    log_builder.init();
    if plan.devtools_suppressed_non_loopback {
        log::warn!("监听非 loopback 地址，已自动关闭默认开启的 DevTools");
    }

    // CI 发布打包专用子命令：显式构建官方 Web WASM 运行时到指定目录
    if args.first().map(String::as_str) == Some("web")
        && args.get(1).map(String::as_str) == Some("build-runtime")
    {
        #[cfg(feature = "web")]
        {
            let cwd = std::env::current_dir()?;
            let workspace_root = arg_value(&args, "--workspace")
                .map(PathBuf::from)
                .or_else(|| ewe::web::runtime_builder::detect_workspace_root(&cwd))
                .context("未找到工作区根目录（需包含 crates/ewe-platform/Cargo.toml），请通过 --workspace 指定")?;
            let out_dir = arg_value(&args, "--out-dir")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    ewe::web::runtime_builder::default_web_runtime_dir(
                        &EwePaths::resolve().cache_dir,
                    )
                });
            let release = !args.iter().any(|a| a == "--debug");
            let manifest = ewe::web::runtime_builder::build_and_sync_web_runtime(
                &ewe::web::runtime_builder::WebRuntimeBuildOptions {
                    workspace_root,
                    out_dir,
                    release,
                },
            )?;
            println!(
                "Web runtime ready: nsh-platform-web v{} (raw={:.2} MB, gz={:.2} MB)",
                manifest.nsh_platform_web_version,
                manifest.wasm_bytes as f64 / (1024.0 * 1024.0),
                manifest.wasm_gz_bytes as f64 / (1024.0 * 1024.0)
            );
            return Ok(());
        }
        #[cfg(not(feature = "web"))]
        {
            anyhow::bail!("当前构建未启用 `web` feature，请使用 `--features web` 重新编译");
        }
    }

    let web_dir = arg_value(&args, "--web-dir").map(PathBuf::from);
    let web_token = arg_value(&args, "--web-token").or_else(|| std::env::var("EWE_WEB_TOKEN").ok());
    let cloud_url = arg_value(&args, "--cloud-url").or_else(|| arg_value(&args, "--hub-url"));
    let connection_mode = arg_value(&args, "--connection-mode");
    let preflight_out = arg_value(&args, "--preflight").map(PathBuf::from);
    let health_receipt = arg_value(&args, "--health-receipt").map(PathBuf::from);
    let reloaded_from = arg_value(&args, "--reloaded-from");
    let recovered_reason_path = arg_value(&args, "--recovered-from-handoff").map(PathBuf::from);
    let devtools = plan.devtools;

    // 统一在入口创建唯一 Tokio Runtime 并进入上下文，消除同步初始化阶段缺少 Reactor 的 panic
    let rt = tokio::runtime::Runtime::new()?;
    let _rt_guard = rt.enter();

    let _scratch = if plan.use_mock_scratch || preflight_out.is_some() {
        let dir = tempfile::Builder::new().prefix("ewe-scratch-").tempdir()?;
        plan.paths.data_dir = dir.path().join("data");
        plan.paths.state_dir = dir.path().join("state");
        Some(dir)
    } else {
        None
    };

    // 跨进程 data_dir 独占锁，防止热切换窗口内新旧 ewe 并发写入同一份 conversations.json
    let _instance_lock = if preflight_out.is_none() {
        let lock = ewe::handoff::InstanceLock::try_acquire(&plan.paths.data_dir)?;
        let _ = ewe::handoff::write_data_schema_version(
            &plan.paths.data_dir,
            ewe::handoff::DATA_SCHEMA_VERSION,
        );
        Some(lock)
    } else {
        None
    };

    let ctx = if plan.dev_defaults {
        AppContext::init_defaults_with_options(
            &plan.shipped_dir,
            plan.paths,
            cloud_url,
            connection_mode.as_deref(),
            plan.mock || preflight_out.is_some(),
        )?
    } else {
        AppContext::init_with_options(
            &plan.shipped_dir,
            plan.paths,
            cloud_url,
            connection_mode.as_deref(),
            plan.mock || preflight_out.is_some(),
        )?
    };

    // P2 隔离预检：在独立临时 data/state 下验证宿主启动、布局与目标能力注册，写报告后立即退出
    if let Some(report_path) = preflight_out {
        let required: Vec<String> = args
            .windows(2)
            .filter(|w| w[0] == "--require-method")
            .map(|w| w[1].clone())
            .collect();
        let methods = ctx.registry.method_names();
        let missing: Vec<String> = required
            .into_iter()
            .filter(|req| !methods.iter().any(|m| m == req))
            .collect();
        let (layout_valid, layout_error) = {
            let guard = ctx.shell.lock().unwrap();
            (guard.last_error.is_none(), guard.last_error.clone())
        };
        let report = ewe::handoff::PreflightReport {
            ok: layout_valid && missing.is_empty(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            modules: ctx
                .registry
                .module_names()
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            registered_host_methods: methods,
            required_methods_missing: missing,
            layout_valid,
            layout_error,
            generated_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        if let Some(parent) = report_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
        ctx.shutdown();
        anyhow::ensure!(
            report.ok,
            "候选版本预检失败，详情见 {}",
            report_path.display()
        );
        return Ok(());
    }

    // 若本次是由 `_handoff` 失败后自动回退启动，向当前活动会话报告明确原因并清理一次性标记文件
    if let Some(reason_path) = recovered_reason_path {
        let reason = std::fs::read_to_string(&reason_path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "候选新版 ewe 未通过启动就绪检查".to_string());
        let _ = std::fs::remove_file(&reason_path);
        log::warn!("[handoff] 已自动回退到当前版本 ewe：{reason}");
        let mut agents = ctx.agents.lock().unwrap();
        let active_id = agents.active_conversation_id().to_string();
        agents.push_system_notice(
            &active_id,
            None,
            ewe_core::agent::SystemNoticeLevel::Warning,
            &format!("候选新版 ewe 启动失败，已自动回退到旧版本：{reason}"),
        );
        agents.save_to_disk();
        agents.sync_snapshot(&mut ctx.snapshots.lock().unwrap());
    } else if let Some(prev_ver) = reloaded_from.filter(|v| !v.trim().is_empty()) {
        // 换版切换成功后，在当前活动会话插入 `Reloaded (vX → vY)` 系统分割标记
        let cur_ver = env!("CARGO_PKG_VERSION");
        let label = format!(
            "Reloaded (v{} → v{})",
            prev_ver.trim().trim_start_matches('v'),
            cur_ver.trim_start_matches('v')
        );
        log::info!("[handoff] {label}");
        let mut agents = ctx.agents.lock().unwrap();
        let active_id = agents.active_conversation_id().to_string();
        agents.push_system_notice(
            &active_id,
            None,
            ewe_core::agent::SystemNoticeLevel::Info,
            &label,
        );
        agents.save_to_disk();
        agents.sync_snapshot(&mut ctx.snapshots.lock().unwrap());
    }

    #[cfg(feature = "desktop")]
    let make_health_cb = move |path: Option<PathBuf>| -> Option<Box<dyn FnOnce() + Send>> {
        path.map(|receipt| {
            Box::new(move || {
                let generation = format!("pid-{}", std::process::id());
                if let Err(err) = ewe::handoff::write_health_receipt(
                    &receipt,
                    env!("CARGO_PKG_VERSION"),
                    &generation,
                ) {
                    log::warn!("[handoff] 写入健康回执失败: {err}");
                }
            }) as Box<dyn FnOnce() + Send>
        })
    };

    match args.first().map(String::as_str) {
        Some("web") => {
            #[cfg(feature = "web")]
            {
                let addr: SocketAddr = arg_value(&args, "--addr")
                    .or_else(|| arg_value(&args, "--web-addr"))
                    .unwrap_or_else(|| "127.0.0.1:8080".to_string())
                    .parse()
                    .context("解析监听地址失败")?;
                let on_ready = health_receipt.map(|receipt| {
                    Box::new(move |_bound: SocketAddr| {
                        let generation = format!("pid-{}", std::process::id());
                        if let Err(err) = ewe::handoff::write_health_receipt(
                            &receipt,
                            env!("CARGO_PKG_VERSION"),
                            &generation,
                        ) {
                            log::warn!("[handoff] 写入健康回执失败: {err}");
                        }
                    }) as Box<dyn FnOnce(SocketAddr) + Send>
                });
                drop(_rt_guard);
                let pctx = ctx.platform_context();
                let res = rt.block_on(async move {
                    ctx.spawn_bridge_projector();
                    let res = tokio::select! {
                        res = ewe::web::serve_with_devtools_and_ready(
                            addr, pctx, web_dir, web_token, devtools, on_ready,
                        ) => res,
                        _ = wait_shutdown_signal() => Ok(()),
                    };
                    ctx.shutdown();
                    res
                });
                // 避免后台 spawn_blocking（如 DevTools stdin 读取线程）阻塞优雅退出与锁释放
                rt.shutdown_timeout(std::time::Duration::from_millis(200));
                res
            }
            #[cfg(not(feature = "web"))]
            {
                anyhow::bail!("当前构建未启用 `web` feature，请使用 `--features web` 重新编译");
            }
        }
        _ => {
            #[cfg(feature = "desktop")]
            {
                let web_addr = match arg_value(&args, "--web-addr") {
                    Some(raw) => Some(raw.parse::<SocketAddr>().context("解析 --web-addr 失败")?),
                    None => None,
                };
                let on_ready = make_health_cb(health_receipt);
                ctx.spawn_bridge_projector();
                let pctx = ctx.platform_context();
                drop(_rt_guard);
                let opts = ewe::desktop::DesktopOptions {
                    web_addr,
                    web_dir,
                    web_token,
                    devtools,
                    on_ready,
                };
                let res = ewe::desktop::run(pctx, opts, rt);
                ctx.shutdown();
                res
            }
            #[cfg(not(feature = "desktop"))]
            {
                #[cfg(feature = "web")]
                {
                    let addr: SocketAddr = arg_value(&args, "--addr")
                        .or_else(|| arg_value(&args, "--web-addr"))
                        .unwrap_or_else(|| "127.0.0.1:8080".to_string())
                        .parse()
                        .context("解析监听地址失败")?;
                    let on_ready = health_receipt.map(|receipt| {
                        Box::new(move |_bound: SocketAddr| {
                            let generation = format!("pid-{}", std::process::id());
                            if let Err(err) = ewe::handoff::write_health_receipt(
                                &receipt,
                                env!("CARGO_PKG_VERSION"),
                                &generation,
                            ) {
                                log::warn!("[handoff] 写入健康回执失败: {err}");
                            }
                        }) as Box<dyn FnOnce(SocketAddr) + Send>
                    });
                    drop(_rt_guard);
                    let pctx = ctx.platform_context();
                    rt.block_on(async move {
                        ctx.spawn_bridge_projector();
                        let res = tokio::select! {
                            res = ewe::web::serve_with_devtools_and_ready(
                                addr, pctx, web_dir, web_token, devtools, on_ready,
                            ) => res,
                            _ = wait_shutdown_signal() => Ok(()),
                        };
                        ctx.shutdown();
                        res
                    })
                }
                #[cfg(not(feature = "web"))]
                {
                    anyhow::bail!("请至少启用 `desktop` 或 `web` feature 之一");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_xdg() -> EwePaths {
        EwePaths {
            config_dir: PathBuf::from("/home/u/.config/ewe"),
            data_dir: PathBuf::from("/home/u/.local/share/ewe"),
            state_dir: PathBuf::from("/home/u/.local/state/ewe"),
            cache_dir: PathBuf::from("/home/u/.cache/ewe"),
        }
    }

    fn make_defaults_tree(root: &Path) -> PathBuf {
        let d = root.join("defaults");
        std::fs::create_dir_all(d.join("layouts")).unwrap();
        std::fs::create_dir_all(d.join("extensions")).unwrap();
        std::fs::create_dir_all(d.join("frame")).unwrap();
        std::fs::write(d.join("layouts/main.json"), "{}").unwrap();
        d
    }

    #[test]
    fn launch_plan_supports_dev_defaults_and_user_modes_with_loopback_devtools_guard() {
        let plan = |args: &[&str]| {
            let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            resolve_launch_plan(&args, true, None, None, sample_xdg())
        };
        let dev_plan = plan(&["web", "--dev-defaults", "--mock"]).unwrap();
        assert!(dev_plan.dev_defaults && dev_plan.devtools);
        let user_plan = plan(&["web", "--no-dev-defaults", "--xdg"]).unwrap();
        assert!(!user_plan.dev_defaults && !user_plan.devtools);
        let user_dev = plan(&["web", "--no-dev-defaults", "--xdg", "--devtools"]).unwrap();
        assert!(!user_dev.dev_defaults && user_dev.devtools);
        assert!(
            plan(&[
                "web",
                "--dev-defaults",
                "--mock",
                "--devtools",
                "--addr",
                "0.0.0.0:8080"
            ])
            .is_err()
        );
    }

    #[test]
    fn debug_build_defaults_to_dev_defaults_and_target_dir_preserving_xdg_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = make_defaults_tree(tmp.path());
        let exe = tmp.path().join("target/debug/ewe");
        let args = vec!["--defaults-dir".into(), defaults.display().to_string()];

        let plan = resolve_launch_plan(&args, true, Some(&exe), None, sample_xdg()).unwrap();
        assert!(plan.dev_defaults);
        assert!(plan.devtools);
        assert!(!plan.mock);
        assert_eq!(plan.paths.data_dir, tmp.path().join("target/ewe-dev/data"));
        assert_eq!(
            plan.paths.state_dir,
            tmp.path().join("target/ewe-dev/state")
        );
        assert_eq!(plan.paths.cache_dir, PathBuf::from("/home/u/.cache/ewe"));
    }

    #[test]
    fn debug_no_dev_defaults_isolates_config_in_target_and_xdg_switches_to_user_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = make_defaults_tree(tmp.path());
        let exe = tmp.path().join("target/debug/ewe");

        let args = vec![
            "--no-dev-defaults".into(),
            "--defaults-dir".into(),
            defaults.display().to_string(),
        ];
        let plan = resolve_launch_plan(&args, true, Some(&exe), None, sample_xdg()).unwrap();
        assert!(!plan.dev_defaults);
        assert!(!plan.devtools);
        assert_eq!(
            plan.paths.config_dir,
            tmp.path().join("target/ewe-dev/config")
        );

        let args_xdg = vec![
            "--no-dev-defaults".into(),
            "--xdg".into(),
            "--devtools".into(),
            "--defaults-dir".into(),
            defaults.display().to_string(),
        ];
        let plan_xdg =
            resolve_launch_plan(&args_xdg, true, Some(&exe), None, sample_xdg()).unwrap();
        assert!(!plan_xdg.dev_defaults);
        assert!(plan_xdg.devtools);
        assert_eq!(plan_xdg.paths, sample_xdg());
    }

    #[test]
    fn release_build_stays_on_xdg_with_devtools_disabled_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = make_defaults_tree(tmp.path());
        let exe = tmp.path().join("target/release/ewe");
        let args = vec!["--defaults-dir".into(), defaults.display().to_string()];

        let plan = resolve_launch_plan(&args, false, Some(&exe), None, sample_xdg()).unwrap();
        assert!(!plan.dev_defaults);
        assert!(!plan.devtools);
        assert_eq!(plan.paths, sample_xdg());
    }

    #[test]
    fn debug_auto_devtools_suppressed_on_non_loopback_while_explicit_devtools_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = make_defaults_tree(tmp.path());
        let exe = tmp.path().join("target/debug/ewe");

        let auto_args = vec![
            "web".into(),
            "--addr".into(),
            "0.0.0.0:8080".into(),
            "--defaults-dir".into(),
            defaults.display().to_string(),
        ];
        let plan = resolve_launch_plan(&auto_args, true, Some(&exe), None, sample_xdg()).unwrap();
        assert!(plan.dev_defaults);
        assert!(!plan.devtools);
        assert!(plan.devtools_suppressed_non_loopback);

        let explicit_args = vec![
            "web".into(),
            "--devtools".into(),
            "--addr".into(),
            "0.0.0.0:8080".into(),
            "--defaults-dir".into(),
            defaults.display().to_string(),
        ];
        assert!(resolve_launch_plan(&explicit_args, true, Some(&exe), None, sample_xdg()).is_err());
    }

    #[test]
    fn arg_value_uses_last_occurrence_supports_equals_and_stops_at_double_dash() {
        let args: Vec<String> = [
            "web",
            "--health-receipt",
            "/tmp/old.json",
            "--health-receipt",
            "/tmp/new.json",
            "--reloaded-from=0.2.0",
            "--",
            "--health-receipt",
            "/tmp/after-sep.json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            arg_value(&args, "--health-receipt").as_deref(),
            Some("/tmp/new.json")
        );
        assert_eq!(arg_value(&args, "--reloaded-from").as_deref(), Some("0.2.0"));
    }
}
