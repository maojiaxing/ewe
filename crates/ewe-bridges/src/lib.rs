//! `ewe-bridges`：可插拔外部系统桥接层。
//!
//! 每个外部后端作为一个独立 feature 模块实现 `ewe_core::bridge::Bridge` 与 `HostModule`：
//! - `feature = "sheepcote"`：`sheepcote` OpenRPC + 多路复用二进制流桥接
//! - 未来可扩展 `feature = "herdr"` 等平级桥接，无需改动 `ewe-core` 与 `ewe-shell`

#[cfg(feature = "sheepcote")]
pub mod sheepcote;
