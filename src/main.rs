//! ewe (/juː/) 跨端宿主统一入口（配置 / 数据 / 状态 / 缓存默认遵循 XDG Base Directory 规范）：
//! - `ewe [--defaults-dir ./defaults] [--config-dir <xdg>] [--data-dir <xdg>] [--state-dir <xdg>] [--cache-dir <xdg>] [--cloud-url wss://...] [--worker-state-dir <dir>] [--web-addr 127.0.0.1:8080] [--web-token <tok>] [--web-dir ./assets/web]`
//!   启动桌面宿主，并可同时在进程内开启 Web 服务供外部访问
//! - `ewe web [--addr 127.0.0.1:8080] [--web-token <tok>] [--defaults-dir ./defaults] [--config-dir <xdg>] [--data-dir <xdg>] [--state-dir <xdg>] [--cache-dir <xdg>] [--cloud-url wss://...] [--worker-state-dir <dir>] [--web-dir ./assets/web]`
//!   以纯 Web 服务模式运行（适合服务器或无头环境；不传 `--web-dir` 时使用编译期内嵌资源）
//! - `ewe web build-runtime|upgrade-runtime [--out-dir <dir>] [--debug]`
//!   原生构建/升级官方 `nsh-platform-web` WASM 运行时与浏览器 JS 资产（跨平台无 shell 脚本依赖）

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

#[cfg(feature = "bridge-sheepcote")]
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

    // 隐藏快速路径 1：由独立 Sheepcote Worker 拉起的 detached PTY holder 子进程
    #[cfg(feature = "bridge-sheepcote")]
    if args.first().map(String::as_str) == Some("--internal-holder") {
        let state_dir = arg_value(&args, "--state-dir")
            .map(PathBuf::from)
            .context("--internal-holder 需要指定 --state-dir <dir>")?;
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(async move {
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            tokio::spawn(async move {
                wait_shutdown_signal().await;
                let _ = shutdown_tx.send(true);
            });
            sheepcote_holder::run_holder_daemon(
                &state_dir,
                sheepcote_holder::ring::DEFAULT_RING_CAPACITY,
                shutdown_rx,
            )
            .await
        });
    }

    // 隐藏快速路径 2：独立运行的 Sheepcote Worker 守护进程（误关 ewe 窗口不中断 Agent/Exec/PTY）
    #[cfg(feature = "bridge-sheepcote")]
    if args.first().map(String::as_str) == Some("--internal-worker") {
        let mut log_builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(
            "info,rolldown=warn,tracing::span=warn",
        ));
    log_builder.init();

    // 原生 Web WASM 运行时构建/升级子命令（无需启动 Worker 或 Web 服务）
    if args.first().map(String::as_str) == Some("web")
        && matches!(
            args.get(1).map(String::as_str),
            Some("build-runtime" | "upgrade-runtime")
        )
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
                    if args.get(1).map(String::as_str) == Some("upgrade-runtime") {
                        EwePaths::resolve().cache_dir.join("nsh-web")
                    } else {
                        workspace_root.join("assets/web/nsh")
                    }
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
        let state_dir = arg_value(&args, "--state-dir")
            .map(PathBuf::from)
            .context("--internal-worker 需要指定 --state-dir <dir>")?;
        let config_path = arg_value(&args, "--config").map(PathBuf::from);
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(async move {
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            tokio::spawn(async move {
                wait_shutdown_signal().await;
                let _ = shutdown_tx.send(true);
            });
            ewe_bridges::sheepcote::run_internal_worker(
                &state_dir,
                config_path.as_deref(),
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

    // 原生 Web WASM 运行时构建/升级子命令（无需启动 Worker 或 Web 服务）
    if args.first().map(String::as_str) == Some("web")
        && matches!(
            args.get(1).map(String::as_str),
            Some("build-runtime" | "upgrade-runtime")
        )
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
                    if args.get(1).map(String::as_str) == Some("upgrade-runtime") {
                        EwePaths::resolve().cache_dir.join("nsh-web")
                    } else {
                        workspace_root.join("assets/web/nsh")
                    }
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
                    ewe::web::serve(addr, pctx, web_dir, web_token).await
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
                ewe::desktop::run(
                    pctx,
                    ewe::desktop::DesktopOptions {
                        web_addr,
                        web_dir,
                        web_token,
                    },
                    rt,
                )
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
                        ewe::web::serve(addr, pctx, web_dir, web_token).await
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
