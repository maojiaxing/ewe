//! `ewe-platform`：所有端侧平台宿主与平台特有怪癖的统一收口 crate：
//! - `wasm32` 目标：导出完整版 `nsh-platform-web`（`browser` feature），供 Web 浏览器通过 WASM 渲染真实 Mod；
//! - `desktop` feature：封装 macOS (`AppKit`) 与 Windows (`Win32`) 原生宿主槽位、布局渲染与 `HostChannel` 桥接；
//! - `web` feature：封装 axum + WebSocket 宿主、`WebModRegistry`、官方 `nsh-platform-web` 静态资产托管，
//!   以及纯 Rust 跨平台的 Web WASM 运行时构建/升级能力（替代外部 shell 脚本）。

#[cfg(target_arch = "wasm32")]
pub use nsh_platform_web::*;

#[cfg(not(target_arch = "wasm32"))]
pub mod context;

#[cfg(all(not(target_arch = "wasm32"), feature = "desktop"))]
pub mod desktop;

#[cfg(all(not(target_arch = "wasm32"), feature = "web"))]
pub mod web;

#[cfg(all(unix, feature = "web"))]
pub mod devtools;
