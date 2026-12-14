//! ewe (/juː/) 跨端宿主统一入口（配置 / 数据 / 状态 / 缓存默认遵循 XDG Base Directory 规范）：
//! - `ewe [--defaults-dir ./defaults] [--config-dir <xdg>] [--data-dir <xdg>] [--state-dir <xdg>] [--cache-dir <xdg>] [--hub-url ws://...] [--web-addr 0.0.0.0:8080] [--web-dir ./assets/web]`
//!   启动桌面宿主，并可同时在进程内开启 Web 服务供外部访问
//! - `ewe web [--addr 0.0.0.0:8080] [--defaults-dir ./defaults] [--config-dir <xdg>] [--data-dir <xdg>] [--state-dir <xdg>] [--cache-dir <xdg>] [--hub-url ws://...] [--web-dir ./assets/web]`
//!   以纯 Web 服务模式运行（适合服务器或无头环境；不传 `--web-dir` 时使用编译期内嵌资源）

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

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();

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
    let hub_url = arg_value(&args, "--hub-url");

    let ctx = AppContext::init(&shipped_dir, paths, hub_url)?;

    match args.first().map(String::as_str) {
        Some("web") => {
            #[cfg(feature = "web")]
            {
                let addr: SocketAddr = arg_value(&args, "--addr")
                    .or_else(|| arg_value(&args, "--web-addr"))
                    .unwrap_or_else(|| "127.0.0.1:8080".to_string())
                    .parse()
                    .context("解析监听地址失败")?;
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(async move {
                    ctx.spawn_bridge_projector();
                    ewe::web::serve(addr, ctx, web_dir).await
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
                ewe::desktop::run(ctx, ewe::desktop::DesktopOptions { web_addr, web_dir })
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
                    let rt = tokio::runtime::Runtime::new()?;
                    rt.block_on(async move {
                        ctx.spawn_bridge_projector();
                        ewe::web::serve(addr, ctx, web_dir).await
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
