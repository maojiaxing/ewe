//! Sheepcote 桥接模块（独立 Worker `LocalIpc` / Cloud WSS + OpenRPC Channel 0 + `Ch >= 1` 帧化二进制流）。

pub mod client;
pub mod module;
pub mod protocol;
pub mod transport;

pub use client::Sheepcote;
pub use module::SheepcoteModule;
pub use transport::{
    EXIT_WITH_PARENT_FLAG, OwnedChildProcess, is_worker_scoped_to_parent, run_internal_worker,
    run_internal_worker_with_options,
};
