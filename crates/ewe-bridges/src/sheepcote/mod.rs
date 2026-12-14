//! Sheepcote 桥接模块（OpenRPC Channel 0 + `Ch >= 1` 帧化二进制流）。

pub mod client;
pub mod module;
pub mod protocol;
pub mod transport;

pub use client::Sheepcote;
pub use module::SheepcoteModule;
