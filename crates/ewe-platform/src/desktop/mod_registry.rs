//! 桌面端动态 Mod 发现、`.nshpkg` 自动编译自签与 `notify` 热重编注册中心：
//! - 启动时扫描 `user_mods_dir`（`mods/`）与 `user_frame_dir`（`frame/`）构建并签名全部 `.nshpkg`；
//! - 运行中通过 `notify` 递归监听源码目录：新增 Mod、修改 `.tsx`/`.ts`/`mod.json` 或删除 Mod 时，
//!   自动防抖重编对应 `.nshpkg`（单调递增 `build_number`）、递增全局 `revision` 并触发宿主刷新。

use anyhow::{Context, Result, bail};
use ewe_shell::devtools::Observations;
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
    pub version: String,
    pub fingerprint: String,
    pub build_number: u64,
    pub revision: Option<String>,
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
    /// 监听根目录的规范化路径。macOS FSEvents 事件路径经过 `/var → /private/var` 等符号链接
    /// 规范化，与原始传入路径前缀不一致，匹配事件时必须使用规范形式。
    canonical_mods_dir: Option<PathBuf>,
    canonical_frame_dir: Option<PathBuf>,
    /// 受信任项目的 `.ewe/mods` 叠加根目录（只读、优先级低于 `user_mods_dir`，绝不覆盖同名用户 Mod）。
    extra_mod_roots: Mutex<Vec<PathBuf>>,
    packages_cache_dir: PathBuf,
    signer: Arc<LocalSigner>,
    entries: Mutex<HashMap<String, DesktopBuiltEntry>>,
    build_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    revision: AtomicU64,
    reload_tx: broadcast::Sender<DesktopModEvent>,
    _watcher: Mutex<Option<RecommendedWatcher>>,
    observations: Option<Arc<Mutex<Observations>>>,
}

impl DesktopModRegistry {
    pub fn new(
        user_mods_dir: PathBuf,
        user_frame_dir: PathBuf,
        packages_cache_dir: PathBuf,
        signer: Arc<LocalSigner>,
    ) -> Arc<Self> {
        Self::with_observations(
            user_mods_dir,
            user_frame_dir,
            packages_cache_dir,
            signer,
            None,
        )
    }

    pub fn with_observations(
        user_mods_dir: PathBuf,
        user_frame_dir: PathBuf,
        packages_cache_dir: PathBuf,
        signer: Arc<LocalSigner>,
        observations: Option<Arc<Mutex<Observations>>>,
    ) -> Arc<Self> {
        let (reload_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            canonical_mods_dir: canonical_existing(&user_mods_dir),
            canonical_frame_dir: canonical_existing(&user_frame_dir),
            user_mods_dir,
            user_frame_dir,
            extra_mod_roots: Mutex::new(Vec::new()),
            packages_cache_dir,
            signer,
            entries: Mutex::new(HashMap::new()),
            build_locks: Mutex::new(HashMap::new()),
            revision: AtomicU64::new(1),
            reload_tx,
            _watcher: Mutex::new(None),
            observations,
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

    /// 主动失效指定 Mod 的内存条目并删除对应签名包（供启用失败/回退立即生效，不依赖删除事件）。
    pub fn invalidate(&self, key: &str) -> bool {
        let Some(entry) = self.entries.lock().unwrap().remove(key) else {
            return false;
        };
        let _ = fs::remove_file(&entry.built.pkg_path);
        self.revision.fetch_add(1, Ordering::AcqRel);
        let _ = self.reload_tx.send(DesktopModEvent::Removed {
            key: key.to_owned(),
        });
        true
    }

    /// 注册受信任项目的 `.ewe/mods` 叠加目录（不覆盖同名用户 Mod）。
    pub fn add_extra_mod_root(&self, dir: PathBuf) {
        let canon = dir.canonicalize().unwrap_or(dir);
        let mut roots = self.extra_mod_roots.lock().unwrap();
        if !roots.contains(&canon) {
            roots.push(canon);
        }
    }

    /// 撤销项目信任时移除叠加目录并失效其签包条目。
    pub fn remove_extra_mod_root(&self, dir: &Path) {
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let mut roots = self.extra_mod_roots.lock().unwrap();
        roots.retain(|p| p != &canon && p != dir);
        drop(roots);
        if let Ok(rd) = fs::read_dir(&canon) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') && !self.user_mods_dir.join(&name).is_dir() {
                    self.invalidate(&name);
                }
            }
        }
    }

    /// 扫描 `mods/*`、`frame/*` 与受信任项目 `.ewe/mods/*` 全部目录并编译签名为 `.nshpkg`。
    pub async fn build_all(&self) -> Result<usize> {
        let mut count = 0;
        let mut seen = HashSet::new();
        let extra = self.extra_mod_roots.lock().unwrap().clone();
        let mut dirs: Vec<(PathBuf, &str)> = vec![
            (self.user_mods_dir.clone(), ""),
            (self.user_frame_dir.clone(), "frame/"),
        ];
        for r in extra {
            dirs.push((r, ""));
        }
        for (dir, prefix) in dirs {
            if !dir.is_dir() {
                continue;
            }
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if !path.is_dir() || !path.join("mod.json").is_file() {
                    continue;
                }
                let name = path.file_name().unwrap().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let key = format!("{prefix}{name}");
                if !seen.insert(key.clone()) {
                    continue;
                }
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

        let fp = fingerprint_dir(&dir).with_context(|| format!("计算桌面 Mod `{key}` 指纹失败"))?;
        let obs_revision = self
            .observations
            .as_ref()
            .map(|obs| obs.lock().unwrap().source(&key, &fp));
        let prev = self.entries.lock().unwrap().get(&key).cloned();
        if let Some(ref existing) = prev
            && existing.fingerprint == fp
        {
            if let (Some(obs), Some(rev)) = (&self.observations, &obs_revision) {
                let _ = obs.lock().unwrap().built(&key, rev, &existing.version);
            }
            return Ok(None);
        }

        let next_build = prev.map(|e| e.build_number + 1).unwrap_or(1);
        let slug = key.replace('/', "-");
        let built_res = build_mod_dir(
            &slug,
            &dir,
            &self.packages_cache_dir,
            &self.signer,
            next_build,
        )
        .await;
        if let (Some(obs), Some(rev)) = (&self.observations, &obs_revision) {
            let current = fingerprint_dir(&dir)?;
            if current != fp {
                obs.lock().unwrap().source(&key, &current);
                bail!("桌面 Mod `{key}` 源码在编译期间已变化");
            }
            if let Err(err) = &built_res {
                let (phase, message) = desktop_build_diagnostic(err);
                obs.lock().unwrap().failed(&key, rev, phase, message);
            }
        }
        let built = built_res?;
        let version = read_mod_version(&dir);
        if let (Some(obs), Some(rev)) = (&self.observations, &obs_revision) {
            if !obs.lock().unwrap().built(&key, rev, &version) {
                bail!("桌面 Mod `{key}` 源码在加载期间已变化");
            }
        }

        log::info!(
            "[desktop-mods] 已构建 `{}` (build={}, fp={}) -> {}",
            key,
            next_build,
            &fp[..fp.len().min(8)],
            built.pkg_path.display()
        );

        let entry = DesktopBuiltEntry {
            built,
            version,
            fingerprint: fp.clone(),
            build_number: next_build,
            revision: obs_revision,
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
            let primary = self.user_mods_dir.join(key);
            if primary.is_dir() && primary.join("mod.json").is_file() {
                return Ok(primary);
            }
            if let Some(extra) = self
                .extra_mod_roots
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.join(key))
                .find(|d| d.is_dir() && d.join("mod.json").is_file())
            {
                return Ok(extra);
            }
            Ok(primary)
        }
    }

    fn key_from_path(&self, path: &Path) -> Option<String> {
        // FSEvents（macOS）会把事件路径规范化（如 `/var → /private/var`），
        // 因此同时尝试原始与规范化前缀，两者任意匹配即可。
        let canonical = canonical_existing(path);
        for candidate in [Some(path), canonical.as_ref().map(|p| p.as_path())] {
            let Some(candidate) = candidate else {
                continue;
            };
            if let Some(key) = self.key_from_candidate(candidate) {
                return Some(key);
            }
        }
        None
    }

    fn key_from_candidate(&self, path: &Path) -> Option<String> {
        for (root, canonical, prefix) in [
            (&self.user_mods_dir, self.canonical_mods_dir.as_ref(), ""),
            (
                &self.user_frame_dir,
                self.canonical_frame_dir.as_ref(),
                "frame/",
            ),
        ] {
            for base in [Some(root.as_path()), canonical.map(|p| p.as_path())] {
                let Some(base) = base else {
                    continue;
                };
                if let Ok(rel) = path.strip_prefix(base) {
                    let first = rel.components().next()?;
                    let first = first.as_os_str().to_string_lossy();
                    if !first.is_empty() && !first.starts_with('.') {
                        return Some(format!("{prefix}{first}"));
                    }
                }
            }
        }
        None
    }
}

impl ewe_devtools::ModBuildHook for DesktopModRegistry {
    fn compile_and_verify<'a>(
        &'a self,
        mod_key: &'a str,
        expected_caps: &'a serde_json::Value,
    ) -> ewe_devtools::BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let _ = self.rebuild_one(mod_key).await?;
            let entry = self
                .get(mod_key)
                .ok_or_else(|| anyhow::anyhow!("未找到桌面 Mod `{mod_key}` 构建产物"))?;
            anyhow::ensure!(
                entry.built.pkg_path.is_file() && entry.built.declared_caps == *expected_caps,
                "桌面 Mod `{mod_key}` 签包缺失或权限声明与获准候选不一致"
            );
            Ok(entry.revision)
        })
    }

    fn invalidate(&self, mod_key: &str) {
        let _ = DesktopModRegistry::invalidate(self, mod_key);
    }
}

fn read_mod_version(dir: &Path) -> String {
    fs::read_to_string(dir.join("mod.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|val| val["version"].as_str().map(str::to_owned))
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "0.0.0".to_string())
}

fn desktop_build_diagnostic(err: &anyhow::Error) -> (&'static str, &'static str) {
    let text = format!("{err:#}");
    if text.contains("mod.json") || text.contains("manifest") {
        ("manifest", "桌面 Mod 清单无效")
    } else {
        ("bundle", "桌面 Mod 构建失败")
    }
}

/// 若路径存在则返回规范化后的绝对路径，否则返回 `None`。
/// 仅用于事件路径与监听根目录的前缀比对，不存在时返回 `None` 而非回退到原路径，
/// 避免把未规范化的路径误当成规范化结果。
fn canonical_existing(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        path.canonicalize().ok()
    } else {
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

        // 破坏 TSX 后重编失败，但仍保留旧构建产物与 builtRevision，并记录脱敏诊断
        fs::write(mod_dir.join("index.tsx"), "export default <<<broken").unwrap();
        assert!(reg.rebuild_one("stats").await.is_err());
        assert_eq!(reg.get("stats").unwrap().build_number, 1);

        let inspected = obs
            .lock()
            .unwrap()
            .inspect("desk-1", "right-sidebar", "stats");
        assert_eq!(inspected["builtRevision"], rev1);
        assert_ne!(inspected["sourceRevision"], rev1);
        assert_eq!(inspected["latestAttempt"]["status"], "failed");
        let diags = obs
            .lock()
            .unwrap()
            .diagnostics("desk-1", "right-sidebar", "stats", 0);
        assert_eq!(diags["items"].as_array().unwrap().len(), 1);
        assert_eq!(diags["items"][0]["phase"], "bundle");

        // 修复后恢复构建并推进 builtRevision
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
