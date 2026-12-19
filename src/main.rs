//! ewe (/juː/) 跨端宿主统一入口（配置 / 数据 / 状态 / 缓存默认遵循 XDG Base Directory 规范）：
//! - `ewe [--defaults-dir ./defaults] [--config-dir <xdg>] [--data-dir <xdg>] [--state-dir <xdg>] [--cache-dir <xdg>] [--cloud-url wss://...] [--web-addr 127.0.0.1:8080] [--web-token <tok>] [--web-dir ./assets/web]`
//!   启动桌面宿主，并可同时在进程内开启 Web 服务供外部访问
//! - `ewe web [--addr 127.0.0.1:8080] [--web-token <tok>] [--defaults-dir ./defaults] [--config-dir <xdg>] [--data-dir <xdg>] [--state-dir <xdg>] [--cache-dir <xdg>] [--cloud-url wss://...] [--web-dir ./assets/web]`
//!   以纯 Web 服务模式运行（缺少或升级 Web WASM 运行时时自动在后台构建并同步到可执行文件同级 `nsh/` 目录）
//! - `ewe web --dev-defaults [--defaults-dir ./defaults]` 直接热加载受信任的仓库源码，使用临时状态与示例数据
//! - `ewe web build-runtime [--out-dir <dir>] [--debug]`
//!   CI 发布打包专用入口：显式输出 `nsh.wasm.gz` 与官方浏览器 JS 到指定目录（如 `--out-dir ./assets/web/nsh`）

#[cfg(any(feature = "web", feature = "desktop"))]
mod dev;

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
    if args.first().is_some_and(|s| s == "dev") {
        #[cfg(any(feature = "web", feature = "desktop"))]
        std::process::exit(dev::run(&args[1..]));
        #[cfg(not(any(feature = "web", feature = "desktop")))]
        {
            println!(r#"{{"error":{{"kind":"unsupported"}}}}"#);
            std::process::exit(2);
        }
    }
    let dev_defaults = args.iter().any(|a| a == "--dev-defaults");
    let devtools = dev_defaults || args.iter().any(|a| a == "--devtools");
    if dev_defaults {
        anyhow::ensure!(
            args.first().is_some_and(|s| s == "web")
                && !args.get(1).is_some_and(|s| s == "build-runtime"),
            "--dev-defaults 仅支持 ewe web --dev-defaults"
        );
        anyhow::ensure!(
            !args.iter().any(|a| matches!(
                a.as_str(),
                "--config-dir" | "--data-dir" | "--state-dir" | "--cloud-url" | "--hub-url"
            )),
            "--dev-defaults 仅使用仓库源码、临时状态与示例数据，不接受个人配置或 Cloud 参数"
        );
    }
    if devtools {
        let is_build_runtime = args.first().is_some_and(|s| s == "web")
            && args.get(1).is_some_and(|s| s == "build-runtime");
        anyhow::ensure!(
            cfg!(any(feature = "web", feature = "desktop")) && !is_build_runtime,
            "DevTools 仅支持 ewe --devtools 或 ewe web --devtools"
        );
        if let Some(raw) = arg_value(&args, "--addr").or_else(|| arg_value(&args, "--web-addr")) {
            anyhow::ensure!(
                raw.parse::<SocketAddr>()?.ip().is_loopback(),
                "DevTools 仅支持 loopback 地址"
            );
        }
    }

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
                    ewe::web::runtime_builder::default_web_runtime_dir(&EwePaths::resolve().cache_dir)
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
    let connection_mode = arg_value(&args, "--connection-mode");

    // 统一在入口创建唯一 Tokio Runtime 并进入上下文，消除同步初始化阶段缺少 Reactor 的 panic
    let rt = tokio::runtime::Runtime::new()?;
    let _rt_guard = rt.enter();

    #[cfg(feature = "web")]
    let _scratch;
    #[cfg(feature = "web")]
    let ctx = if dev_defaults {
        _scratch = tempfile::Builder::new().prefix("ewe-defaults-").tempdir()?;
        AppContext::init_defaults(&shipped_dir, _scratch.path(), paths.cache_dir)?
    } else {
        AppContext::init_with_connection_mode(
            &shipped_dir,
            paths,
            cloud_url,
            connection_mode.as_deref(),
        )?
    };
    #[cfg(not(feature = "web"))]
    let ctx = AppContext::init_with_connection_mode(
        &shipped_dir,
        paths,
        cloud_url,
        connection_mode.as_deref(),
    )?;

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
                        res = ewe::web::serve_with_devtools(addr, pctx, web_dir, web_token, devtools) => res,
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
                        devtools,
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
