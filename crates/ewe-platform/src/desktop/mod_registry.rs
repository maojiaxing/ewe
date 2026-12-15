//! 桌面端动态 Mod 发现、`.nshpkg` 自动编译自签与 `notify` 热重编注册中心：
//! - 启动时扫描 `user_mods_dir`（`mods/`）与 `user_frame_dir`（`frame/`）构建并签名全部 `.nshpkg`；
//! - 运行中通过 `notify` 递归监听源码目录：新增 Mod、修改 `.tsx`/`.ts`/`mod.json` 或删除 Mod 时，
//!   自动防抖重编对应 `.nshpkg`（单调递增 `build_number`）、递增全局 `revision` 并触发宿主刷新。

use anyhow::{Context, Result, bail};
use ewe_shell::mods::{
    builder::{BuiltMod, build_mod_dir},
    signer::LocalSigner,
    sync::fingerprint_dir,
};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::{Mutex as AsyncMutex, broadcast};

#[derive(Debug, Clone)]
pub struct DesktopBuiltEntry {
    pub built: BuiltMod,
    pub fingerprint: String,
    pub build_number: u64,
}

#[derive(Debug, Clone)]
pub enum DesktopModEvent {
    Rebuilt {
        key: String,
        build_number: u64,
        fingerprint: String,
    },
    Removed {
        key: String,
    },
}

pub struct DesktopModRegistry {
    user_mods_dir: PathBuf,
    user_frame_dir: PathBuf,
    packages_cache_dir: PathBuf,
    signer: Arc<LocalSigner>,
    entries: Mutex<HashMap<String, DesktopBuiltEntry>>,
    build_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    revision: AtomicU64,
    reload_tx: broadcast::Sender<DesktopModEvent>,
    _watcher: Mutex<Option<RecommendedWatcher>>,
}

impl DesktopModRegistry {
    pub fn new(
        user_mods_dir: PathBuf,
        user_frame_dir: PathBuf,
        packages_cache_dir: PathBuf,
        signer: Arc<LocalSigner>,
    ) -> Arc<Self> {
        let (reload_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            user_mods_dir,
            user_frame_dir,
            packages_cache_dir,
            signer,
            entries: Mutex::new(HashMap::new()),
            build_locks: Mutex::new(HashMap::new()),
            revision: AtomicU64::new(1),
            reload_tx,
            _watcher: Mutex::new(None),
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DesktopModEvent> {
        self.reload_tx.subscribe()
    }

    pub fn get(&self, key: &str) -> Option<DesktopBuiltEntry> {
        self.entries.lock().unwrap().get(key).cloned()
    }

    pub fn build_number(&self, key: &str) -> u64 {
        self.entries
            .lock()
            .unwrap()
            .get(key)
            .map(|e| e.build_number)
            .unwrap_or(0)
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 扫描 `mods/*` 与 `frame/*` 全部目录并编译签名为 `.nshpkg`。
    pub async fn build_all(&self) -> Result<usize> {
        let mut count = 0;
        for (dir, prefix) in [(&self.user_mods_dir, ""), (&self.user_frame_dir, "frame/")] {
            if !dir.is_dir() {
                continue;
            }
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if !path.is_dir() || !path.join("mod.json").is_file() {
                    continue;
                }
                let name = path.file_name().unwrap().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let key = format!("{prefix}{name}");
                self.rebuild_one(&key).await?;
                count += 1;
            }
        }
        Ok(count)
    }

    /// 按需编译/重编指定 Mod（若目录或 `mod.json` 已删除则从注册表移除；指纹未变则跳过）。
    pub async fn rebuild_one(&self, raw_key: &str) -> Result<Option<DesktopModEvent>> {
        let key = raw_key.trim().trim_start_matches('/').to_string();
        let lock = {
            let mut locks = self.build_locks.lock().unwrap();
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        let dir = self.resolve_mod_dir(&key)?;
        if !dir.is_dir() || !dir.join("mod.json").is_file() {
            let removed = self.entries.lock().unwrap().remove(&key);
            if removed.is_some() {
                self.revision.fetch_add(1, Ordering::AcqRel);
                let ev = DesktopModEvent::Removed { key: key.clone() };
                let _ = self.reload_tx.send(ev.clone());
                log::info!("[desktop-mods] 检测到 Mod `{key}` 已移除，已从注册表卸载");
                return Ok(Some(ev));
            }
            return Ok(None);
        }

        let fp = fingerprint_dir(&dir)
            .with_context(|| format!("计算桌面 Mod `{key}` 指纹失败"))?;
        let prev = self.entries.lock().unwrap().get(&key).cloned();
        if let Some(ref existing) = prev
            && existing.fingerprint == fp
        {
            return Ok(None);
        }

        let next_build = prev.map(|e| e.build_number + 1).unwrap_or(1);
        let slug = key.replace('/', "-");
        let built = build_mod_dir(
            &slug,
            &dir,
            &self.packages_cache_dir,
            &self.signer,
            next_build,
        )
        .await?;

        log::info!(
            "[desktop-mods] 已构建 `{}` (build={}, fp={}) -> {}",
            key,
            next_build,
            &fp[..fp.len().min(8)],
            built.pkg_path.display()
        );

        let entry = DesktopBuiltEntry {
            built,
            fingerprint: fp.clone(),
            build_number: next_build,
        };
        self.entries.lock().unwrap().insert(key.clone(), entry);
        self.revision.fetch_add(1, Ordering::AcqRel);

        let ev = DesktopModEvent::Rebuilt {
            key,
            build_number: next_build,
            fingerprint: fp,
        };
        let _ = self.reload_tx.send(ev.clone());
        Ok(Some(ev))
    }

    /// 启动 `notify` 文件系统监听：运行中新增/修改/删除 Mod 时自动重编 `.nshpkg` 并通知宿主刷新。
    pub fn start_watcher(self: &Arc<Self>, state_tx: broadcast::Sender<()>) {
        let mut slot = self._watcher.lock().unwrap();
        if slot.is_some() {
            return;
        }
        let (fs_tx, mut fs_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<PathBuf>>();
        let watcher_res = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res
                && matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                )
                && !event.paths.is_empty()
            {
                let _ = fs_tx.send(event.paths);
            }
        });
        let Ok(mut watcher) = watcher_res else {
            log::warn!("[desktop-mods] 初始化 Mod 热重编监听器失败，将继续使用启动时构建缓存");
            return;
        };
        if self.user_mods_dir.is_dir() {
            let _ = watcher.watch(&self.user_mods_dir, RecursiveMode::Recursive);
        }
        if self.user_frame_dir.is_dir() {
            let _ = watcher.watch(&self.user_frame_dir, RecursiveMode::Recursive);
        }
        *slot = Some(watcher);
        drop(slot);

        let reg = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(first_paths) = fs_rx.recv().await {
                let mut dirty_keys = HashSet::new();
                for p in first_paths {
                    if let Some(k) = reg.key_from_path(&p) {
                        dirty_keys.insert(k);
                    }
                }
                // 250ms 防抖聚合（避免编辑器保存/新建目录的连续事件触发多次编译）
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                while let Ok(more) = fs_rx.try_recv() {
                    for p in more {
                        if let Some(k) = reg.key_from_path(&p) {
                            dirty_keys.insert(k);
                        }
                    }
                }

                let mut any_changed = false;
                for key in dirty_keys {
                    match reg.rebuild_one(&key).await {
                        Ok(Some(_)) => any_changed = true,
                        Ok(None) => {}
                        Err(err) => {
                            log::error!("[desktop-mods] 热重编 Mod `{key}` 失败: {err}");
                        }
                    }
                }
                if any_changed {
                    let _ = state_tx.send(());
                }
            }
        });
    }

    fn resolve_mod_dir(&self, key: &str) -> Result<PathBuf> {
        if let Some(screen) = key.strip_prefix("frame/") {
            validate_segment(screen)?;
            Ok(self.user_frame_dir.join(screen))
        } else {
            validate_segment(key)?;
            Ok(self.user_mods_dir.join(key))
        }
    }

    fn key_from_path(&self, path: &Path) -> Option<String> {
        if let Ok(rel) = path.strip_prefix(&self.user_mods_dir) {
            let first = rel.components().next()?.as_os_str().to_string_lossy();
            if !first.is_empty() && !first.starts_with('.') {
                return Some(first.into_owned());
            }
        }
        if let Ok(rel) = path.strip_prefix(&self.user_frame_dir) {
            let first = rel.components().next()?.as_os_str().to_string_lossy();
            if !first.is_empty() && !first.starts_with('.') {
                return Some(format!("frame/{first}"));
            }
        }
        None
    }
}

fn validate_segment(seg: &str) -> Result<()> {
    if seg.is_empty()
        || seg.starts_with('.')
        || seg.contains('/')
        || seg.contains('\\')
        || seg.contains("..")
    {
        bail!("非法的桌面 Mod 名称 `{seg}`");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn watcher_discovers_new_mod_and_rebuilds_nshpkg_on_edit() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("ewe-desk-mods-{}-{nanos}", std::process::id()));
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

        // 1. 运行中动态新增一个 Mod，应被 notify 自动发现并编译成 .nshpkg (build=1)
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
            DesktopModEvent::Rebuilt { key, build_number, .. } => {
                assert_eq!(key, "hello-mod");
                assert_eq!(build_number, 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let built1 = reg.get("hello-mod").unwrap();
        assert!(built1.built.pkg_path.is_file());
        assert!(state_rx.try_recv().is_ok());

        // 2. 运行中修改该 Mod 源码，应自动重编并递增 build_number -> 2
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
            DesktopModEvent::Rebuilt { key, build_number, .. } => {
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
}
