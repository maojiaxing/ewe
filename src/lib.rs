//! ewe (/juː/) 跨端宿主库：装配 `ewe-core`、`ewe-shell`、`ewe-bridges` 与 `ewe-platform`（macOS / Windows / Web / WASM）。

pub mod bootstrap;
pub mod handoff;

#[cfg(feature = "desktop")]
pub use ewe_platform::desktop;

#[cfg(feature = "web")]
pub use ewe_platform::web;
