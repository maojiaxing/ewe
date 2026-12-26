//! 桌面原生宿主模块（macOS + Windows 单一 VM 单渲染树），支持同时挂载内置 Web 服务与独立受信任审批子进程。

pub mod host;
pub mod trusted_ui;

use crate::context::PlatformContext;
use anyhow::Result;
use std::net::SocketAddr;
use std::path::PathBuf;

pub struct DesktopOptions {
    /// 若指定，则在桌面进程内同步拉起 Web 服务（共享同一份 PlatformContext / HostRegistry）
    pub web_addr: Option<SocketAddr>,
    /// 可选：覆盖内置 `assets/web/` 资源的磁盘静态目录（用于本地开发调试）
    pub web_dir: Option<PathBuf>,
    /// 可选：当 `--web-addr` 绑定非 loopback 地址时的鉴权 Token
    pub web_token: Option<String>,
    /// 是否显式开启本机 DevTools IPC 服务（默认关闭；与内置 Web 共享同一服务）
    pub devtools: bool,
    /// 可选：在扩展构建完成、可选 Web 监听绑定就绪后触发（供 P2 `_handoff` 延迟写入健康回执）
    pub on_ready: Option<Box<dyn FnOnce() + Send>>,
}

pub fn run(ctx: PlatformContext, opts: DesktopOptions, rt: tokio::runtime::Runtime) -> Result<()> {
    host::run_with_options(ctx, opts, rt)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(crate) async fn wait_desktop_shutdown_signal() {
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
