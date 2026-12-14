//! ewe (/juː/) 跨端宿主库：装配 `ewe-core`、`ewe-shell`、`ewe-bridges` 与 `desktop`/`web` 端侧适配。

pub mod bootstrap;

#[cfg(feature = "desktop")]
pub mod desktop;

#[cfg(feature = "web")]
pub mod web;
