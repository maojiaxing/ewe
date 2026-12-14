//! 桌面原生宿主模块（macOS + Windows），支持同时挂载内置 Web 服务供外部访问。

pub mod bridge;
pub mod renderer;
#[cfg(target_os = "macos")]
pub mod slot_macos;
#[cfg(target_os = "windows")]
pub mod slot_windows;

use crate::bootstrap::AppContext;
use anyhow::Result;
use ewe_shell::mods::{builder::build_mod_dir, signer::LocalSigner};
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;

pub struct DesktopOptions {
    /// 若指定，则在桌面进程内同步拉起 Web 服务（共享同一份 AppContext / HostRegistry）
    pub web_addr: Option<SocketAddr>,
    /// 可选：覆盖内置 `assets/web/` 资源的磁盘静态目录（用于本地开发调试）
    pub web_dir: Option<PathBuf>,
}

pub fn run(ctx: AppContext, opts: DesktopOptions) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let _enter = rt.enter();
    ctx.spawn_bridge_projector();

    // 1. 初始化本机密钥（XDG data）并从同步后的目录构建 `mods/*` 与 `frame/*` 到 XDG cache
    let signer = LocalSigner::load_or_init(&ctx.paths.signer_keys_dir())?;
    let packages_cache_dir = ctx.paths.packages_cache_dir();
    let mut built_mods = HashMap::new();
    for (dir, prefix) in [(&ctx.user_mods_dir, ""), (&ctx.user_frame_dir, "frame/")] {
        if dir.is_dir() {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    let name = path.file_name().unwrap().to_string_lossy().to_string();
                    if name.starts_with('.') {
                        continue;
                    }
                    let key = format!("{prefix}{name}");
                    let built = rt.block_on(build_mod_dir(
                        &key.replace('/', "-"),
                        &path,
                        &packages_cache_dir,
                        &signer,
                        1,
                    ))?;
                    log::info!("已本地构建 `{}` -> {}", key, built.pkg_path.display());
                    built_mods.insert(key, built);
                }
            }
        }
    }

    log::info!(
        "桌面宿主就绪：共构建 {} 个 Mod（已统一接入 HostRegistry、LiveReads 脏检测与 COPY_SEQ 隔离）",
        built_mods.len()
    );

    // 2. 若配置了 --web-addr，则在当前进程内拉起 Web 服务，与桌面端共享同一份状态
    #[cfg(feature = "web")]
    if let Some(addr) = opts.web_addr {
        log::info!("桌面端同时开启外部 Web 服务: http://{addr}");
        rt.block_on(crate::web::serve(addr, ctx, opts.web_dir))?;
    }

    #[cfg(not(feature = "web"))]
    if opts.web_addr.is_some() {
        log::warn!("当前构建未启用 `web` feature，已忽略 --web-addr");
    }

    Ok(())
}
