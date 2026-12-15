//! ewe (/juː/) 跨端宿主统一入口（配置 / 数据 / 状态 / 缓存默认遵循 XDG Base Directory 规范）：
//! - `ewe [--defaults-dir ./defaults] [--config-dir <xdg>] [--data-dir <xdg>] [--state-dir <xdg>] [--cache-dir <xdg>] [--cloud-url wss://...] [--worker-state-dir <dir>] [--web-addr 127.0.0.1:8080] [--web-token <tok>] [--web-dir ./assets/web]`
//!   启动桌面宿主，并可同时在进程内开启 Web 服务供外部访问
//! - `ewe web [--addr 127.0.0.1:8080] [--web-token <tok>] [--defaults-dir ./defaults] [--config-dir <xdg>] [--data-dir <xdg>] [--state-dir <xdg>] [--cache-dir <xdg>] [--cloud-url wss://...] [--worker-state-dir <dir>] [--web-dir ./assets/web]`
//!   以纯 Web 服务模式运行（缺少或升级 Web WASM 运行时时自动在后台构建并缓存到 XDG `cache_dir/nsh-web/`）
//! - `ewe web build-runtime [--out-dir <dir>] [--debug]`
//!   CI 发布打包专用入口：显式输出 `nsh.wasm.gz` 与官方浏览器 JS 到指定目录（如 `--out-dir ./assets/web/nsh`）

use anyhow::{Context, Result};
use ewe::bootstrap::AppContext;
use ewe_shell::paths::EwePaths;
use std::net::SocketAddr;
use std::path::PathBuf;

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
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

/// 监听父进程持有的 `stdin` 管道 EOF（跨平台：macOS / Linux / Windows）。
/// 使用独立 OS 线程而非 Tokio blocking 池，避免收到 SIGTERM 提前退出时 `Runtime::drop` 阻塞。
#[cfg(feature = "bridge-sheepcote")]
fn spawn_parent_exit_watcher(shutdown_tx: tokio::sync::watch::Sender<bool>, label: &'static str) {
    let _ = std::thread::Builder::new()
        .name(format!("ewe-parent-watcher-{label}"))
        .spawn(move || {
            use std::io::Read;
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            log::info!("[{label}] 检测到父进程已退出（stdin EOF），触发优雅关闭");
            let _ = shutdown_tx.send(true);
        });
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // 隐藏快速路径 1：由 Sheepcote Worker 拉起的 PTY holder 子进程
    #[cfg(feature = "bridge-sheepcote")]
    if args.first().map(String::as_str) == Some("--internal-holder") {
        let state_dir = arg_value(&args, "--state-dir")
            .map(PathBuf::from)
            .context("--internal-holder 需要指定 --state-dir <dir>")?;
        let exit_with_parent = args
            .iter()
            .any(|a| a == ewe_bridges::sheepcote::EXIT_WITH_PARENT_FLAG);
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(async move {
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            if exit_with_parent {
                spawn_parent_exit_watcher(shutdown_tx.clone(), "internal-holder");
            }
            tokio::spawn(async move {
                wait_shutdown_signal().await;
                let _ = shutdown_tx.send(true);
            });
            if *shutdown_rx.borrow() {
                return Ok(());
            }
            sheepcote_holder::run_holder_daemon(
                &state_dir,
                sheepcote_holder::ring::DEFAULT_RING_CAPACITY,
                shutdown_rx,
            )
            .await
        });
    }

    // 隐藏快速路径 2：Sheepcote Worker 进程（release 独立守护；非 release 随 ewe 窗口/进程销毁）
    #[cfg(feature = "bridge-sheepcote")]
    if args.first().map(String::as_str) == Some("--internal-worker") {
        let mut log_builder =
            env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(
                "info,rolldown=warn,tracing::span=warn",
            ));
        log_builder.init();

        let state_dir = arg_value(&args, "--state-dir")
            .map(PathBuf::from)
            .context("--internal-worker 需要指定 --state-dir <dir>")?;
        let config_path = arg_value(&args, "--config").map(PathBuf::from);
        let exit_with_parent = args
            .iter()
            .any(|a| a == ewe_bridges::sheepcote::EXIT_WITH_PARENT_FLAG);
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(async move {
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            if exit_with_parent {
                spawn_parent_exit_watcher(shutdown_tx.clone(), "internal-worker");
            }
            tokio::spawn(async move {
                wait_shutdown_signal().await;
                let _ = shutdown_tx.send(true);
            });
            ewe_bridges::sheepcote::run_internal_worker_with_options(
                &state_dir,
                config_path.as_deref(),
                exit_with_parent,
                shutdown_rx,
            )
            .await
        });
    }

    let mut log_builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(
            "info,rolldown=warn,tracing::span=warn",
        ));
    log_builder.init();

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
                .unwrap_or_else(|| EwePaths::resolve().cache_dir.join("nsh-web"));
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

    let shipped_dir = arg_value(&args, "--defaults-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./defaults"));

    let mut paths = EwePaths::resolve();
    if let Some(dir) = arg_value(&args, "--config-dir") {
        paths.config_dir = PathBuf::from(dir);
    }
    if let Some(dir) = arg_value(&args, "--data-dir") {
        paths.data_dir = PathBuf::from(dir);
    }
    if let Some(dir) = arg_value(&args, "--state-dir") {
        paths.state_dir = PathBuf::from(dir);
    }
    if let Some(dir) = arg_value(&args, "--cache-dir") {
        paths.cache_dir = PathBuf::from(dir);
    }

    let web_dir = arg_value(&args, "--web-dir").map(PathBuf::from);
    let web_token = arg_value(&args, "--web-token").or_else(|| std::env::var("EWE_WEB_TOKEN").ok());
    let cloud_url = arg_value(&args, "--cloud-url").or_else(|| arg_value(&args, "--hub-url"));
    let worker_state_dir = arg_value(&args, "--worker-state-dir").map(PathBuf::from);

    // 统一在入口创建唯一 Tokio Runtime 并进入上下文，消除同步初始化阶段缺少 Reactor 的 panic
    let rt = tokio::runtime::Runtime::new()?;
    let _rt_guard = rt.enter();

    let ctx = AppContext::init(&shipped_dir, paths, cloud_url, worker_state_dir)?;

    match args.first().map(String::as_str) {
        Some("web") => {
            #[cfg(feature = "web")]
            {
                let addr: SocketAddr = arg_value(&args, "--addr")
                    .or_else(|| arg_value(&args, "--web-addr"))
                    .unwrap_or_else(|| "127.0.0.1:8080".to_string())
                    .parse()
                    .context("解析监听地址失败")?;
                drop(_rt_guard);
                let pctx = ctx.platform_context();
                rt.block_on(async move {
                    ctx.spawn_bridge_projector();
                    let res = tokio::select! {
                        res = ewe::web::serve(addr, pctx, web_dir, web_token) => res,
                        _ = wait_shutdown_signal() => Ok(()),
                    };
                    ctx.shutdown();
                    res
                })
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
                ctx.spawn_bridge_projector();
                let pctx = ctx.platform_context();
                drop(_rt_guard);
                let res = ewe::desktop::run(
                    pctx,
                    ewe::desktop::DesktopOptions {
                        web_addr,
                        web_dir,
                        web_token,
                    },
                    rt,
                );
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
                    drop(_rt_guard);
                    let pctx = ctx.platform_context();
                    rt.block_on(async move {
                        ctx.spawn_bridge_projector();
                        let res = tokio::select! {
                            res = ewe::web::serve(addr, pctx, web_dir, web_token) => res,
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
