//! Sheepcote 桥接模块（独立 Worker `LocalIpc` / Cloud WSS + OpenRPC Channel 0 + `Ch >= 1` 帧化二进制流）。

pub mod client;
pub mod daemon;
pub mod exec_v1;
pub mod module;
pub mod protocol;
pub mod transport;

pub use client::{LocalWorkerOptions, Sheepcote};
pub use daemon::{
    ConnectionMode, connection_mode_from_env, parse_connection_mode, resolve_embedded_runtime_dir,
    run_embedded_holder_cli, run_embedded_worker_cli, stop_embedded_service,
};
pub use module::SheepcoteModule;
