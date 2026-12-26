//! Host/platform adapter hooks decoupling `ewe-devtools` from `ewe-platform` (`web` & `desktop`).

use ewe_core::{agent::AgentManager, host::HostRegistry};
use ewe_shell::engine::ShellEngine;
pub use ewe_shell::mods::catalog::{BoxFuture, ModBuildHook};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// Minimal host runtime context required by DevTools (constructed from `PlatformContext`).
#[derive(Clone)]
pub struct DevContext {
    pub shell: Arc<Mutex<ShellEngine>>,
    pub agents: Arc<Mutex<AgentManager>>,
    pub registry: Arc<HostRegistry>,
    pub dev_defaults: bool,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub user_mods_dir: PathBuf,
    pub user_frame_dir: PathBuf,
    pub state_tx: broadcast::Sender<()>,
}

impl DevContext {
    pub fn notify_state_changed(&self) {
        let _ = self.state_tx.send(());
    }

    pub fn uses_extensions(&self) -> bool {
        self.user_mods_dir
            .file_name()
            .and_then(|s| s.to_str())
            == Some("extensions")
    }
}

/// Web NSH runtime probe hook (read-only; never triggers an implicit runtime build).
pub trait WebRuntimeHook: Send + Sync {
    /// Ordered candidate directories containing NSH web runtime assets (`nsh.wasm`, `nsh.js`, `browser/*`).
    fn runtime_search_dirs(&self, cache_dir: &Path, public_dir: Option<&Path>) -> Vec<PathBuf>;

    /// Official JS filenames expected under `<root>/browser/`.
    fn browser_js_files(&self) -> &'static [&'static str];

    /// Whether a ready-to-serve NSH web runtime is currently present on disk.
    fn is_ready(&self, cache_dir: &Path, public_dir: Option<&Path>) -> bool;
}
