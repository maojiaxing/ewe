//! Web 端 Mod 目录薄封装：所有发现、指纹、缓存、防抖监听、ESM 编译与 `Observations` 埋点均已收口至
//! `ewe_shell::mods::catalog::ModCatalog`。

use anyhow::Result;
use ewe_shell::devtools::Observations;
pub use ewe_shell::mods::catalog::{ModCatalog, ModReloadEvent, WebModBundle, WebModSummary};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// Web 端 Mod 编译注册中心（薄包装 `ewe_shell::mods::catalog::ModCatalog`）。
pub struct WebModRegistry(Arc<ModCatalog>);

impl WebModRegistry {
    pub fn new(user_mods_dir: PathBuf, user_frame_dir: PathBuf, cache_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self(ModCatalog::new_web(
            user_mods_dir,
            user_frame_dir,
            cache_dir,
        )))
    }

    pub(super) fn with_observations(
        user_mods_dir: PathBuf,
        user_frame_dir: PathBuf,
        cache_dir: PathBuf,
        observations: Option<Arc<Mutex<Observations>>>,
    ) -> Arc<Self> {
        Arc::new(Self(ModCatalog::with_observations_web(
            user_mods_dir,
            user_frame_dir,
            cache_dir,
            observations,
        )))
    }

    pub fn add_extra_mod_root(&self, dir: PathBuf) {
        self.0.add_extra_mod_root(dir);
    }

    pub fn remove_extra_mod_root(&self, dir: &Path) {
        self.0.remove_extra_mod_root(dir);
    }

    pub fn subscribe_reload(&self) -> broadcast::Receiver<ModReloadEvent> {
        self.0.subscribe_reload()
    }

    pub fn resolve_mod_dir(&self, raw_key: &str) -> Result<(String, PathBuf)> {
        self.0.resolve_mod_dir(raw_key)
    }

    pub fn list_mod_keys(&self) -> Vec<String> {
        self.0.list_mod_keys()
    }

    pub async fn get_or_compile(&self, raw_key: &str) -> Result<Arc<WebModBundle>> {
        self.0.get_or_compile(raw_key).await
    }

    pub fn invalidate(&self, key: &str) {
        let _ = self.0.invalidate(key);
    }

    pub async fn allowed_methods_for(&self, key: &str) -> Result<Vec<String>> {
        self.0.allowed_methods_for(key).await
    }

    pub async fn list_summaries(&self) -> Vec<WebModSummary> {
        self.0.list_summaries().await
    }

    pub fn start_watcher(&self) {
        self.0.start_web_watcher();
    }
}

impl ewe_devtools::ModBuildHook for WebModRegistry {
    fn compile_and_verify<'a>(
        &'a self,
        mod_key: &'a str,
        expected_caps: &'a serde_json::Value,
    ) -> ewe_devtools::BoxFuture<'a, Result<Option<String>>> {
        self.0.compile_and_verify(mod_key, expected_caps)
    }

    fn invalidate(&self, mod_key: &str) {
        let _ = self.0.invalidate(mod_key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn compiles_all_shipped_mods_and_frames_for_web() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cache =
            std::env::temp_dir().join(format!("ewe-web-mods-test-{}-{nanos}", std::process::id()));
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("defaults");
        let reg = WebModRegistry::new(
            defaults_dir.join("mods"),
            defaults_dir.join("frame"),
            cache.clone(),
        );

        for key in reg.list_mod_keys() {
            let bundle = reg
                .get_or_compile(&key)
                .await
                .unwrap_or_else(|e| panic!("web bundle failed for {key}: {e}"));
            assert!(!bundle.js_code.is_empty(), "empty bundle for {key}");
            assert!(!bundle.allowed_methods.is_empty(), "empty caps for {key}");
            let cached = reg.get_or_compile(&key).await.unwrap();
            assert_eq!(cached.fingerprint, bundle.fingerprint);
        }

        let _ = fs::remove_dir_all(&cache);
    }
}
