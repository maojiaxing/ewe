//! 桌面端 Mod 目录薄封装：所有发现、指纹、防抖监听、`.nshpkg` 构建与 `Observations` 埋点均已收口至
//! `ewe_shell::mods::catalog::ModCatalog`。

use anyhow::Result;
use ewe_shell::devtools::Observations;
pub use ewe_shell::mods::catalog::{DesktopBuiltEntry, DesktopModEvent, ModCatalog};
use ewe_shell::mods::signer::LocalSigner;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// 桌面端 `.nshpkg` Mod 注册中心（薄包装 `ewe_shell::mods::catalog::ModCatalog`）。
pub struct DesktopModRegistry(Arc<ModCatalog>);

impl DesktopModRegistry {
    pub fn new(
        user_mods_dir: PathBuf,
        user_frame_dir: PathBuf,
        packages_cache_dir: PathBuf,
        signer: Arc<LocalSigner>,
    ) -> Arc<Self> {
        Arc::new(Self(ModCatalog::new_desktop(
            user_mods_dir,
            user_frame_dir,
            packages_cache_dir,
            signer,
        )))
    }

    pub fn with_observations(
        user_mods_dir: PathBuf,
        user_frame_dir: PathBuf,
        packages_cache_dir: PathBuf,
        signer: Arc<LocalSigner>,
        observations: Option<Arc<Mutex<Observations>>>,
    ) -> Arc<Self> {
        Arc::new(Self(ModCatalog::with_observations_desktop(
            user_mods_dir,
            user_frame_dir,
            packages_cache_dir,
            signer,
            observations,
        )))
    }

    pub fn revision(&self) -> u64 {
        self.0.revision()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DesktopModEvent> {
        self.0.subscribe()
    }

    pub fn get(&self, key: &str) -> Option<DesktopBuiltEntry> {
        self.0.get(key)
    }

    pub fn build_number(&self, key: &str) -> u64 {
        self.0.build_number(key)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn invalidate(&self, key: &str) -> bool {
        self.0.invalidate(key)
    }

    pub fn add_extra_mod_root(&self, dir: PathBuf) {
        self.0.add_extra_mod_root(dir);
    }

    pub fn remove_extra_mod_root(&self, dir: &Path) {
        self.0.remove_extra_mod_root(dir);
    }

    pub async fn build_all(&self) -> Result<usize> {
        self.0.build_all().await
    }

    pub async fn rebuild_one(&self, raw_key: &str) -> Result<Option<DesktopModEvent>> {
        self.0.rebuild_one(raw_key).await
    }

    pub fn start_watcher(&self, state_tx: broadcast::Sender<()>) {
        self.0.start_desktop_watcher(state_tx);
    }
}

impl ewe_devtools::ModBuildHook for DesktopModRegistry {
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
    async fn watcher_discovers_new_mod_and_rebuilds_nshpkg_on_edit() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("ewe-desk-mods-{}-{nanos}", std::process::id()));
        let mods_dir = base.join("mods");
        let frame_dir = base.join("frame");
        let pkgs_dir = base.join("packages");
        let keys_dir = base.join("keys");
        fs::create_dir_all(&mods_dir).unwrap();
        fs::create_dir_all(&frame_dir).unwrap();

        let signer = Arc::new(LocalSigner::load_or_init(&keys_dir).unwrap());
        let reg = DesktopModRegistry::new(mods_dir.clone(), frame_dir, pkgs_dir, signer);
        let (state_tx, mut state_rx) = broadcast::channel(16);
        let mut mod_rx = reg.subscribe();
        reg.start_watcher(state_tx);

        let demo_dir = mods_dir.join("hello-mod");
        fs::create_dir_all(&demo_dir).unwrap();
        fs::write(
            demo_dir.join("mod.json"),
            r#"{"id":"mod.local.hello","name":"Hello","version":"0.1.0","entry":"index.tsx"}"#,
        )
        .unwrap();
        fs::write(
            demo_dir.join("index.tsx"),
            r#"import { mount, Text, View } from "nsh"; mount(() => <View><Text>v1</Text></View>);"#,
        )
        .unwrap();

        let ev1 = tokio::time::timeout(std::time::Duration::from_secs(10), mod_rx.recv())
            .await
            .expect("timed out waiting for new mod auto-build")
            .unwrap();
        match ev1 {
            DesktopModEvent::Rebuilt {
                key, build_number, ..
            } => {
                assert_eq!(key, "hello-mod");
                assert_eq!(build_number, 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let built1 = reg.get("hello-mod").unwrap();
        assert!(built1.built.pkg_path.is_file());
        assert!(state_rx.try_recv().is_ok());

        fs::write(
            demo_dir.join("index.tsx"),
            r#"import { mount, Text, View } from "nsh"; mount(() => <View><Text>v2</Text></View>);"#,
        )
        .unwrap();

        let ev2 = tokio::time::timeout(std::time::Duration::from_secs(10), mod_rx.recv())
            .await
            .expect("timed out waiting for modified mod auto-rebuild")
            .unwrap();
        match ev2 {
            DesktopModEvent::Rebuilt {
                key, build_number, ..
            } => {
                assert_eq!(key, "hello-mod");
                assert_eq!(build_number, 2);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let built2 = reg.get("hello-mod").unwrap();
        assert!(built2.built.pkg_path.is_file());
        assert_ne!(built1.built.pkg_path, built2.built.pkg_path);

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn observations_preserve_last_built_revision_when_rebuild_fails() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("ewe-desk-obs-{}-{nanos}", std::process::id()));
        let mods_dir = base.join("mods");
        let frame_dir = base.join("frame");
        let pkgs_dir = base.join("packages");
        let keys_dir = base.join("keys");
        let mod_dir = mods_dir.join("stats");
        fs::create_dir_all(&mod_dir).unwrap();
        fs::create_dir_all(&frame_dir).unwrap();
        fs::write(
            mod_dir.join("mod.json"),
            r#"{"id":"mod.local.stats","name":"Stats","version":"0.1.0","entry":"index.tsx"}"#,
        )
        .unwrap();
        fs::write(
            mod_dir.join("index.tsx"),
            r#"import { mount, Text, View } from "nsh"; mount(() => <View><Text>ok</Text></View>);"#,
        )
        .unwrap();

        let obs = Arc::new(Mutex::new(Observations::new(
            "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            vec![],
        )));
        obs.lock().unwrap().connect_with_platform("desk-1", "macos");

        let signer = Arc::new(LocalSigner::load_or_init(&keys_dir).unwrap());
        let reg = DesktopModRegistry::with_observations(
            mods_dir,
            frame_dir,
            pkgs_dir,
            signer,
            Some(obs.clone()),
        );
        assert!(reg.rebuild_one("stats").await.unwrap().is_some());
        let entry1 = reg.get("stats").unwrap();
        let rev1 = entry1.revision.clone().expect("built revision recorded");

        fs::write(mod_dir.join("index.tsx"), "export default <<<broken").unwrap();
        assert!(reg.rebuild_one("stats").await.is_err());
        assert_eq!(reg.get("stats").unwrap().build_number, 1);

        let inspected = obs.lock().unwrap().inspect("desk-1", "toolbox", "stats");
        assert_eq!(inspected["builtRevision"], rev1);
        assert_ne!(inspected["sourceRevision"], rev1);
        assert_eq!(inspected["latestAttempt"]["status"], "failed");
        let diags = obs
            .lock()
            .unwrap()
            .diagnostics("desk-1", "toolbox", "stats", 0);
        assert_eq!(diags["items"].as_array().unwrap().len(), 1);
        assert_eq!(diags["items"][0]["phase"], "bundle");

        fs::write(
            mod_dir.join("index.tsx"),
            r#"import { mount, Text, View } from "nsh"; mount(() => <View><Text>fixed</Text></View>);"#,
        )
        .unwrap();
        assert!(reg.rebuild_one("stats").await.unwrap().is_some());
        let entry2 = reg.get("stats").unwrap();
        assert_eq!(entry2.build_number, 2);
        assert_ne!(entry2.revision.as_deref(), Some(rev1.as_str()));

        let _ = fs::remove_dir_all(&base);
    }
}
