//! 跨端统一 Mod 目录发现、安全路径校验、指纹/版本追踪、编译/签名调度与 `notify` 热重载中心。
//!
//! 同时服务 Web（ESM Bundle 缓存）与 Desktop（`.nshpkg` 签名包缓存），
//! 消除双端平台层重复的目录扫描、FSEvents 规范化路径匹配、防抖监听、并发编译去重与 `Observations` 诊断逻辑。

use crate::devtools::Observations;
use crate::mods::{builder::bundle_mod_dir, sdk::sdk_fingerprint, sync::fingerprint_dir};
#[cfg(feature = "nshpkg")]
use crate::mods::{
    builder::{BuiltMod, build_mod_dir},
    signer::LocalSigner,
};
use anyhow::{Context, Result, bail};
use ewe_core::host::approved_host_methods;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::{Mutex as AsyncMutex, broadcast};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 跨端 Mod 编译校验与缓存失效钩子（下沉至 `ewe-shell`，`ewe-devtools` 重导出以消除循环依赖）。
pub trait ModBuildHook: Send + Sync {
    /// 编译（或签包 `.nshpkg`）指定 `mod_key`，验证其 `declared_caps` 与 `expected_caps` 一致，
    /// 并返回观测到的构建修订号。
    fn compile_and_verify<'a>(
        &'a self,
        mod_key: &'a str,
        expected_caps: &'a Value,
    ) -> BoxFuture<'a, Result<Option<String>>>;

    /// 启用失败或回滚时立即失效指定 `mod_key` 的缓存或签包产物。
    fn invalidate(&self, mod_key: &str);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebModBundle {
    pub key: String,
    pub mod_id: String,
    pub name: String,
    pub version: String,
    pub fingerprint: String,
    #[serde(default)]
    pub sdk_fingerprint: String,
    pub declared_caps: Value,
    pub allowed_methods: Vec<String>,
    pub js_code: String,
    #[serde(skip)]
    pub revision: Option<String>,
}

impl WebModBundle {
    /// 返回绑定插件源码指纹与内置 SDK 指纹的 HTTP ETag 值（含双引号）。
    pub fn etag(&self) -> String {
        format!("\"{}-{}\"", self.fingerprint, self.sdk_fingerprint)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebModSummary {
    pub key: String,
    pub mod_id: String,
    pub name: String,
    pub version: String,
    pub fingerprint: String,
    pub allowed_methods: Vec<String>,
}

impl From<&WebModBundle> for WebModSummary {
    fn from(b: &WebModBundle) -> Self {
        Self {
            key: b.key.clone(),
            mod_id: b.mod_id.clone(),
            name: b.name.clone(),
            version: b.version.clone(),
            fingerprint: b.fingerprint.clone(),
            allowed_methods: b.allowed_methods.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModReloadEvent {
    pub key: String,
    pub fingerprint: String,
}

#[cfg(feature = "nshpkg")]
#[derive(Debug, Clone)]
pub struct DesktopBuiltEntry {
    pub built: BuiltMod,
    pub version: String,
    pub fingerprint: String,
    pub build_number: u64,
    pub revision: Option<String>,
}

#[cfg(feature = "nshpkg")]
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

enum CatalogBackend {
    Bundle {
        cache_dir: PathBuf,
        entries: Mutex<HashMap<String, Arc<WebModBundle>>>,
        reload_tx: broadcast::Sender<ModReloadEvent>,
    },
    #[cfg(feature = "nshpkg")]
    NshPkg {
        packages_cache_dir: PathBuf,
        signer: Arc<LocalSigner>,
        entries: Mutex<HashMap<String, DesktopBuiltEntry>>,
        reload_tx: broadcast::Sender<DesktopModEvent>,
    },
}

/// 跨端统一的 Mod 目录与编译注册中心（Web Bundle 与 Desktop `.nshpkg` 共用）。
pub struct ModCatalog {
    user_mods_dir: PathBuf,
    user_frame_dir: PathBuf,
    /// 监听根目录的规范化路径（兼容 macOS FSEvents `/var -> /private/var` 前缀）。
    canonical_mods_dir: Option<PathBuf>,
    canonical_frame_dir: Option<PathBuf>,
    /// 受信任项目的 `.ewe/mods` 叠加根目录（只读、优先级低于 `user_mods_dir`，绝不覆盖同名用户 Mod）。
    extra_mod_roots: Mutex<Vec<PathBuf>>,
    compile_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    revision: AtomicU64,
    _watcher: Mutex<Option<RecommendedWatcher>>,
    observations: Option<Arc<Mutex<Observations>>>,
    backend: CatalogBackend,
}

impl ModCatalog {
    /// 创建 Web 端 ESM Bundle 模式目录。
    pub fn new_web(user_mods_dir: PathBuf, user_frame_dir: PathBuf, cache_dir: PathBuf) -> Arc<Self> {
        Self::with_observations_web(user_mods_dir, user_frame_dir, cache_dir, None)
    }

    pub fn with_observations_web(
        user_mods_dir: PathBuf,
        user_frame_dir: PathBuf,
        cache_dir: PathBuf,
        observations: Option<Arc<Mutex<Observations>>>,
    ) -> Arc<Self> {
        let (reload_tx, _) = broadcast::channel(64);
        let bundle_cache_dir = cache_dir.join("web-bundles");
        let _ = fs::create_dir_all(&bundle_cache_dir);
        Arc::new(Self {
            canonical_mods_dir: canonical_existing(&user_mods_dir),
            canonical_frame_dir: canonical_existing(&user_frame_dir),
            user_mods_dir,
            user_frame_dir,
            extra_mod_roots: Mutex::new(Vec::new()),
            compile_locks: Mutex::new(HashMap::new()),
            revision: AtomicU64::new(1),
            _watcher: Mutex::new(None),
            observations,
            backend: CatalogBackend::Bundle {
                cache_dir: bundle_cache_dir,
                entries: Mutex::new(HashMap::new()),
                reload_tx,
            },
        })
    }

    /// 创建 Desktop 端 `.nshpkg` 签包模式目录。
    #[cfg(feature = "nshpkg")]
    pub fn new_desktop(
        user_mods_dir: PathBuf,
        user_frame_dir: PathBuf,
        packages_cache_dir: PathBuf,
        signer: Arc<LocalSigner>,
    ) -> Arc<Self> {
        Self::with_observations_desktop(
            user_mods_dir,
            user_frame_dir,
            packages_cache_dir,
            signer,
            None,
        )
    }

    #[cfg(feature = "nshpkg")]
    pub fn with_observations_desktop(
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
            compile_locks: Mutex::new(HashMap::new()),
            revision: AtomicU64::new(1),
            _watcher: Mutex::new(None),
            observations,
            backend: CatalogBackend::NshPkg {
                packages_cache_dir,
                signer,
                entries: Mutex::new(HashMap::new()),
                reload_tx,
            },
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn len(&self) -> usize {
        match &self.backend {
            CatalogBackend::Bundle { entries, .. } => entries.lock().unwrap().len(),
            #[cfg(feature = "nshpkg")]
            CatalogBackend::NshPkg { entries, .. } => entries.lock().unwrap().len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 注册受信任项目的 `.ewe/mods` 叠加目录（不覆盖已有同名用户 Mod）。
    pub fn add_extra_mod_root(&self, dir: PathBuf) {
        let canon = dir.canonicalize().unwrap_or(dir);
        {
            let mut roots = self.extra_mod_roots.lock().unwrap();
            if !roots.contains(&canon) {
                roots.push(canon.clone());
            }
        }
        #[cfg(feature = "nshpkg")]
        if let CatalogBackend::NshPkg { .. } = &self.backend {
            let _ = &self.user_mods_dir;
        }
        let reload_tx_web = match &self.backend {
            CatalogBackend::Bundle { reload_tx, .. } => Some(reload_tx),
            #[cfg(feature = "nshpkg")]
            CatalogBackend::NshPkg { .. } => None,
        };
        if let Some(reload_tx) = reload_tx_web
            && let Ok(rd) = fs::read_dir(&canon)
        {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.is_dir() && path.join("mod.json").is_file() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.starts_with('.') && !self.user_mods_dir.join(&name).is_dir() {
                        let _ = reload_tx.send(ModReloadEvent {
                            key: name,
                            fingerprint: String::new(),
                        });
                    }
                }
            }
        }
    }

    /// 撤销项目信任时移除叠加目录并立即失效其缓存/签包条目。
    pub fn remove_extra_mod_root(&self, dir: &Path) {
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        {
            let mut roots = self.extra_mod_roots.lock().unwrap();
            roots.retain(|p| p != &canon && p != dir);
        }
        if let Ok(rd) = fs::read_dir(&canon) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') && !self.user_mods_dir.join(&name).is_dir() {
                    self.invalidate(&name);
                    match &self.backend {
                        CatalogBackend::Bundle { reload_tx, .. } => {
                            let _ = reload_tx.send(ModReloadEvent {
                                key: name,
                                fingerprint: String::new(),
                            });
                        }
                        #[cfg(feature = "nshpkg")]
                        CatalogBackend::NshPkg { .. } => {}
                    }
                }
            }
        }
    }

    /// 主动失效指定 Mod 的缓存条目（Desktop 模式同时删除对应 `.nshpkg` 文件并推送卸载事件）。
    pub fn invalidate(&self, key: &str) -> bool {
        match &self.backend {
            CatalogBackend::Bundle { entries, .. } => {
                let removed = entries.lock().unwrap().remove(key).is_some();
                if removed {
                    self.revision.fetch_add(1, Ordering::AcqRel);
                }
                removed
            }
            #[cfg(feature = "nshpkg")]
            CatalogBackend::NshPkg {
                entries, reload_tx, ..
            } => {
                let Some(entry) = entries.lock().unwrap().remove(key) else {
                    return false;
                };
                let _ = fs::remove_file(&entry.built.pkg_path);
                self.revision.fetch_add(1, Ordering::AcqRel);
                let _ = reload_tx.send(DesktopModEvent::Removed {
                    key: key.to_owned(),
                });
                true
            }
        }
    }

    /// 枚举当前可用的全部 Mod 与 Frame key（含受信任项目叠加目录，去重且用户 Mod 优先）。
    pub fn list_mod_keys(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut keys = Vec::new();
        let extra_roots = self.extra_mod_roots.lock().unwrap().clone();
        let mut scan_roots: Vec<(PathBuf, &str)> = vec![
            (self.user_mods_dir.clone(), ""),
            (self.user_frame_dir.clone(), "frame/"),
        ];
        for r in extra_roots {
            scan_roots.push((r, ""));
        }
        for (root, prefix) in scan_roots {
            let Ok(rd) = fs::read_dir(&root) else {
                continue;
            };
            for entry in rd.flatten() {
                let path = entry.path();
                if !path.is_dir() || !path.join("mod.json").is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let full = format!("{prefix}{name}");
                if seen.insert(full.clone()) {
                    keys.push(full);
                }
            }
        }
        keys.sort();
        keys
    }

    /// 校验并返回合法 Mod key 对应的源码目录（要求存在且含 `mod.json`）。
    pub fn resolve_mod_dir(&self, raw_key: &str) -> Result<(String, PathBuf)> {
        let (canonical, dir) = self.resolve_mod_dir_unchecked(raw_key)?;
        if !dir.is_dir() || !dir.join("mod.json").is_file() {
            bail!("Mod `{canonical}` 不存在或缺少 mod.json");
        }
        Ok((canonical, dir))
    }

    fn resolve_mod_dir_unchecked(&self, raw_key: &str) -> Result<(String, PathBuf)> {
        let key = raw_key.trim().trim_start_matches('/');
        if key.is_empty() {
            bail!("Mod key 不能为空");
        }
        if let Some(screen) = key.strip_prefix("frame/") {
            validate_segment(screen)?;
            Ok((format!("frame/{screen}"), self.user_frame_dir.join(screen)))
        } else {
            validate_segment(key)?;
            let primary = self.user_mods_dir.join(key);
            if primary.is_dir() && primary.join("mod.json").is_file() {
                return Ok((key.to_string(), primary));
            }
            if let Some(extra) = self
                .extra_mod_roots
                .lock()
                .unwrap()
                .iter()
                .map(|root| root.join(key))
                .find(|d| d.is_dir() && d.join("mod.json").is_file())
            {
                return Ok((key.to_string(), extra));
            }
            Ok((key.to_string(), primary))
        }
    }

    fn acquire_key_lock(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.compile_locks.lock().unwrap();
        locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub fn key_from_path(&self, path: &Path) -> Option<String> {
        let canonical = canonical_existing(path);
        for candidate in [Some(path), canonical.as_deref()] {
            let Some(candidate) = candidate else {
                continue;
            };
            for (root, canonical_root, prefix) in [
                (&self.user_mods_dir, self.canonical_mods_dir.as_deref(), ""),
                (
                    &self.user_frame_dir,
                    self.canonical_frame_dir.as_deref(),
                    "frame/",
                ),
            ] {
                for base in [Some(root.as_path()), canonical_root] {
                    let Some(base) = base else {
                        continue;
                    };
                    if let Ok(rel) = candidate.strip_prefix(base) {
                        let first = rel.components().next()?;
                        let first = first.as_os_str().to_string_lossy();
                        if !first.is_empty() && !first.starts_with('.') {
                            return Some(format!("{prefix}{first}"));
                        }
                    }
                }
            }
        }
        None
    }

    // ─── Web Bundle 模式 API ────────────────────────────────────────────────

    pub fn subscribe_reload(&self) -> broadcast::Receiver<ModReloadEvent> {
        match &self.backend {
            CatalogBackend::Bundle { reload_tx, .. } => reload_tx.subscribe(),
            #[cfg(feature = "nshpkg")]
            CatalogBackend::NshPkg { .. } => {
                panic!("subscribe_reload called on desktop NshPkg ModCatalog")
            }
        }
    }

    /// 获取或按需编译指定 Mod（Web ESM Bundle），优先命中内存与磁盘指纹缓存并对同 key 并发编译去重。
    pub async fn get_or_compile(&self, raw_key: &str) -> Result<Arc<WebModBundle>> {
        let (cache_dir, entries) = match &self.backend {
            CatalogBackend::Bundle {
                cache_dir, entries, ..
            } => (cache_dir, entries),
            #[cfg(feature = "nshpkg")]
            CatalogBackend::NshPkg { .. } => {
                bail!("get_or_compile 仅适用于 Web Bundle 模式 ModCatalog");
            }
        };

        let (key, dir) = self.resolve_mod_dir(raw_key)?;
        let lock = self.acquire_key_lock(&key);
        let _guard = lock.lock().await;

        let fp = fingerprint_dir(&dir).with_context(|| format!("计算 Mod `{key}` 目录指纹失败"))?;
        let sdk_fp = sdk_fingerprint();
        let revision = self
            .observations
            .as_ref()
            .map(|obs| obs.lock().unwrap().source(&key, &fp));
        if let Some(hit) = entries
            .lock()
            .unwrap()
            .get(&key)
            .filter(|b| b.fingerprint == fp && b.sdk_fingerprint == sdk_fp && b.revision == revision)
            .cloned()
        {
            return Ok(hit);
        }

        // 尝试命中磁盘缓存（同时绑定插件源码指纹与内置 SDK 指纹，升级 ewe 或改动 SDK 后自动重编）
        let cache_file = disk_cache_path(cache_dir, &key, &fp, sdk_fp);
        if cache_file.is_file()
            && let Ok(raw) = fs::read_to_string(&cache_file)
            && let Ok(mut cached) = serde_json::from_str::<WebModBundle>(&raw)
            && cached.fingerprint == fp
            && cached.sdk_fingerprint == sdk_fp
            && cached.key == key
        {
            cached.revision = revision;
            self.record_web_build(&cached)?;
            let arc = Arc::new(cached);
            entries.lock().unwrap().insert(key.clone(), arc.clone());
            return Ok(arc);
        }

        // 调用跨端 bundle_mod_dir 编译 TSX -> ESM
        let folder_slug = key.replace('/', "-");
        let result = bundle_mod_dir(&folder_slug, &dir, 1).await;
        if let (Some(obs), Some(rev)) = (&self.observations, &revision) {
            let current = fingerprint_dir(&dir)?;
            if current != fp {
                obs.lock().unwrap().source(&key, &current);
                bail!("Mod 源码在编译期间已变化");
            }
            if let Err(err) = &result {
                let (phase, message) = build_diagnostic(err);
                obs.lock().unwrap().failed(&key, rev, phase, &message);
            }
        }
        let bundled = result?;
        let allowed_methods = approved_host_methods(&bundled.declared_caps);
        let bundle = Arc::new(WebModBundle {
            key: key.clone(),
            mod_id: bundled.mod_id,
            name: bundled.mod_name,
            version: bundled.version,
            fingerprint: fp.clone(),
            sdk_fingerprint: sdk_fp.to_string(),
            declared_caps: bundled.declared_caps,
            allowed_methods,
            js_code: bundled.js_code,
            revision,
        });
        self.record_web_build(&bundle)?;

        if let Ok(serialized) = serde_json::to_string(&*bundle) {
            if let Err(err) =
                ewe_core::copy_store::write_atomic(&cache_file, serialized.as_bytes())
            {
                log::warn!(
                    "[web-mods] 原子写入磁盘缓存失败 ({}): {err}",
                    cache_file.display()
                );
            } else {
                prune_stale_disk_caches(cache_dir, &key, &cache_file);
            }
        }
        entries.lock().unwrap().insert(key.clone(), bundle.clone());
        self.revision.fetch_add(1, Ordering::AcqRel);
        log::info!(
            "[web-mods] 已编译 Mod `{key}` (v{}, fp={}, sdk={}, caps={})",
            bundle.version,
            &fp[..fp.len().min(8)],
            &sdk_fp[..sdk_fp.len().min(8)],
            bundle.allowed_methods.len()
        );
        Ok(bundle)
    }

    fn record_web_build(&self, bundle: &WebModBundle) -> Result<()> {
        if let (Some(obs), Some(rev)) = (&self.observations, &bundle.revision)
            && !obs.lock().unwrap().built(&bundle.key, rev, &bundle.version)
        {
            bail!("Mod 源码在加载期间已变化");
        }
        Ok(())
    }

    /// 获取某个 Mod 的已批准 RPC 白名单（优先读缓存，否则触发编译）。
    pub async fn allowed_methods_for(&self, key: &str) -> Result<Vec<String>> {
        if let CatalogBackend::Bundle { entries, .. } = &self.backend
            && let Some(hit) = entries.lock().unwrap().get(key).cloned()
        {
            return Ok(hit.allowed_methods.clone());
        }
        let compiled = self.get_or_compile(key).await?;
        Ok(compiled.allowed_methods.clone())
    }

    /// 列出全部已安装 Mod 的摘要信息。
    pub async fn list_summaries(&self) -> Vec<WebModSummary> {
        let mut out = Vec::new();
        for key in self.list_mod_keys() {
            match self.get_or_compile(&key).await {
                Ok(b) => out.push(WebModSummary::from(b.as_ref())),
                Err(err) => {
                    log::warn!("[web-mods] 跳过编译失败的 Mod `{key}`: {err}");
                }
            }
        }
        out
    }

    /// 启动 Web 模式文件系统监听，源码变更时自动失效缓存并广播 `v1.mod.reloaded`。
    pub fn start_web_watcher(self: &Arc<Self>) {
        self.start_watcher_inner(None);
    }

    // ─── Desktop `.nshpkg` 模式 API ─────────────────────────────────────────

    #[cfg(feature = "nshpkg")]
    pub fn subscribe(&self) -> broadcast::Receiver<DesktopModEvent> {
        match &self.backend {
            CatalogBackend::NshPkg { reload_tx, .. } => reload_tx.subscribe(),
            CatalogBackend::Bundle { .. } => {
                panic!("subscribe called on web Bundle ModCatalog")
            }
        }
    }

    #[cfg(feature = "nshpkg")]
    pub fn get(&self, key: &str) -> Option<DesktopBuiltEntry> {
        match &self.backend {
            CatalogBackend::NshPkg { entries, .. } => entries.lock().unwrap().get(key).cloned(),
            CatalogBackend::Bundle { .. } => None,
        }
    }

    #[cfg(feature = "nshpkg")]
    pub fn build_number(&self, key: &str) -> u64 {
        self.get(key).map(|e| e.build_number).unwrap_or(0)
    }

    /// 扫描 `mods/*`、`frame/*` 与受信任项目 `.ewe/mods/*` 全部目录并编译签名为 `.nshpkg`。
    #[cfg(feature = "nshpkg")]
    pub async fn build_all(&self) -> Result<usize> {
        let keys = self.list_mod_keys();
        let mut count = 0;
        for key in keys {
            self.rebuild_one(&key).await?;
            count += 1;
        }
        Ok(count)
    }

    /// 按需编译/重编指定 Desktop Mod（若目录或 `mod.json` 已删除则卸载；指纹未变则跳过）。
    #[cfg(feature = "nshpkg")]
    pub async fn rebuild_one(&self, raw_key: &str) -> Result<Option<DesktopModEvent>> {
        let (packages_cache_dir, signer, entries, reload_tx) = match &self.backend {
            CatalogBackend::NshPkg {
                packages_cache_dir,
                signer,
                entries,
                reload_tx,
            } => (packages_cache_dir, signer, entries, reload_tx),
            CatalogBackend::Bundle { .. } => {
                bail!("rebuild_one 仅适用于 Desktop NshPkg 模式 ModCatalog");
            }
        };

        let (key, dir) = self.resolve_mod_dir_unchecked(raw_key)?;
        let lock = self.acquire_key_lock(&key);
        let _guard = lock.lock().await;

        if !dir.is_dir() || !dir.join("mod.json").is_file() {
            let removed = entries.lock().unwrap().remove(&key);
            if removed.is_some() {
                self.revision.fetch_add(1, Ordering::AcqRel);
                let ev = DesktopModEvent::Removed { key: key.clone() };
                let _ = reload_tx.send(ev.clone());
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
        let prev = entries.lock().unwrap().get(&key).cloned();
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
        let built_res =
            build_mod_dir(&slug, &dir, packages_cache_dir, signer, next_build).await;
        if let (Some(obs), Some(rev)) = (&self.observations, &obs_revision) {
            let current = fingerprint_dir(&dir)?;
            if current != fp {
                obs.lock().unwrap().source(&key, &current);
                bail!("桌面 Mod `{key}` 源码在编译期间已变化");
            }
            if let Err(err) = &built_res {
                let (phase, message) = build_diagnostic(err);
                obs.lock().unwrap().failed(&key, rev, phase, &message);
            }
        }
        let built = built_res?;
        let version = read_mod_version(&dir);
        if let (Some(obs), Some(rev)) = (&self.observations, &obs_revision)
            && !obs.lock().unwrap().built(&key, rev, &version)
        {
            bail!("桌面 Mod `{key}` 源码在加载期间已变化");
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
        entries.lock().unwrap().insert(key.clone(), entry);
        self.revision.fetch_add(1, Ordering::AcqRel);

        let ev = DesktopModEvent::Rebuilt {
            key,
            build_number: next_build,
            fingerprint: fp,
        };
        let _ = reload_tx.send(ev.clone());
        Ok(Some(ev))
    }

    /// 启动 Desktop 模式文件系统监听：运行中新增/修改/删除 Mod 时自动重编 `.nshpkg` 并通知宿主刷新。
    #[cfg(feature = "nshpkg")]
    pub fn start_desktop_watcher(self: &Arc<Self>, state_tx: broadcast::Sender<()>) {
        self.start_watcher_inner(Some(state_tx));
    }

    // ─── 统一文件系统防抖监听实现 ───────────────────────────────────────────

    fn start_watcher_inner(self: &Arc<Self>, _state_tx: Option<broadcast::Sender<()>>) {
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
            log::warn!("[mods] 初始化 Mod 热重载监听器失败，将继续使用缓存与按需指纹校验");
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

        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(first_paths) = fs_rx.recv().await {
                let mut dirty_keys = HashSet::new();
                {
                    let Some(reg) = weak.upgrade() else { break };
                    for p in first_paths {
                        if let Some(k) = reg.key_from_path(&p) {
                            dirty_keys.insert(k);
                        }
                    }
                }
                // 250ms 防抖聚合（避免编辑器保存/新建目录的连续事件触发多次编译）
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let Some(reg) = weak.upgrade() else { break };
                while let Ok(more) = fs_rx.try_recv() {
                    for p in more {
                        if let Some(k) = reg.key_from_path(&p) {
                            dirty_keys.insert(k);
                        }
                    }
                }

                match &reg.backend {
                    CatalogBackend::Bundle {
                        entries, reload_tx, ..
                    } => {
                        for key in dirty_keys {
                            let prev_fp = entries
                                .lock()
                                .unwrap()
                                .remove(&key)
                                .map(|b| b.fingerprint.clone());
                            let Ok((_, dir)) = reg.resolve_mod_dir(&key) else {
                                if let Some(obs) = &reg.observations {
                                    let mut obs = obs.lock().unwrap();
                                    let rev = obs.source(&key, "");
                                    obs.failed(&key, &rev, "manifest", "未找到 Mod 或 mod.json");
                                }
                                continue;
                            };
                            let Ok(next_fp) = fingerprint_dir(&dir) else {
                                continue;
                            };
                            if let Some(obs) = &reg.observations {
                                obs.lock().unwrap().source(&key, &next_fp);
                            }
                            if prev_fp.as_deref() == Some(next_fp.as_str()) {
                                continue;
                            }
                            log::info!(
                                "[web-mods] 检测到 Mod `{key}` 源码变更，已触发热重载 (fp={})",
                                &next_fp[..next_fp.len().min(8)]
                            );
                            let _ = reload_tx.send(ModReloadEvent {
                                key,
                                fingerprint: next_fp,
                            });
                        }
                    }
                    #[cfg(feature = "nshpkg")]
                    CatalogBackend::NshPkg { .. } => {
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
                        if any_changed && let Some(tx) = &_state_tx {
                            let _ = tx.send(());
                        }
                    }
                }
            }
        });
    }
}

impl ModBuildHook for ModCatalog {
    fn compile_and_verify<'a>(
        &'a self,
        mod_key: &'a str,
        expected_caps: &'a Value,
    ) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            match &self.backend {
                CatalogBackend::Bundle { .. } => {
                    let bundle = self.get_or_compile(mod_key).await?;
                    anyhow::ensure!(
                        bundle.declared_caps == *expected_caps,
                        "Web Mod `{mod_key}` 权限声明与获准候选不一致"
                    );
                    Ok(bundle.revision.clone())
                }
                #[cfg(feature = "nshpkg")]
                CatalogBackend::NshPkg { .. } => {
                    let _ = self.rebuild_one(mod_key).await?;
                    let entry = self
                        .get(mod_key)
                        .ok_or_else(|| anyhow::anyhow!("未找到桌面 Mod `{mod_key}` 构建产物"))?;
                    anyhow::ensure!(
                        entry.built.pkg_path.is_file()
                            && entry.built.declared_caps == *expected_caps,
                        "桌面 Mod `{mod_key}` 签包缺失或权限声明与获准候选不一致"
                    );
                    Ok(entry.revision)
                }
            }
        })
    }

    fn invalidate(&self, mod_key: &str) {
        let _ = ModCatalog::invalidate(self, mod_key);
    }
}

fn disk_cache_path(cache_dir: &Path, key: &str, fp: &str, sdk_fp: &str) -> PathBuf {
    let safe = key.replace('/', "__");
    cache_dir.join(format!("{safe}-{fp}-{sdk_fp}.json"))
}

fn is_hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_disk_cache_for_key(file_name: &str, key: &str) -> bool {
    let safe = key.replace('/', "__");
    let Some(suffix) = file_name
        .strip_prefix(&safe)
        .and_then(|s| s.strip_prefix('-'))
        .and_then(|s| s.strip_suffix(".json"))
    else {
        return false;
    };
    // 同时匹配新版 `{key}-{fp}-{sdk_fp}.json` 与历史 `{key}-{fp}.json`，升级后自动清理旧缓存
    if is_hex16(suffix) {
        return true;
    }
    suffix
        .split_once('-')
        .is_some_and(|(fp, sdk_fp)| is_hex16(fp) && is_hex16(sdk_fp))
}

/// 每个 Mod 仅保留最新 1 份磁盘缓存（`keep_file`），清理同 key 的历史指纹文件，避免 `web-bundles/` 无限膨胀。
fn prune_stale_disk_caches(cache_dir: &Path, key: &str, keep_file: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep_file {
            continue;
        }
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| is_disk_cache_for_key(name, key))
        {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(feature = "nshpkg")]
fn read_mod_version(dir: &Path) -> String {
    fs::read_to_string(dir.join("mod.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|val| val["version"].as_str().map(str::to_owned))
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "0.0.0".to_string())
}

// 编译器原文可能含源码、令牌或绝对路径，只保留确认过的相对文件名和错误类别。
fn build_diagnostic(err: &anyhow::Error) -> (&'static str, String) {
    if let Some(e) = err.downcast_ref::<serde_json::Error>() {
        return (
            "manifest",
            format!("mod.json:{}:{} 解析失败", e.line(), e.column()),
        );
    }
    let raw = err.to_string();
    let full = format!("{err:#}");
    if raw.lines().next().is_some_and(|s| s.contains("入口文件"))
        || full.contains("mod.json")
        || full.contains("manifest")
    {
        return ("manifest", "Mod 清单或入口文件无效".into());
    }
    let file = raw
        .lines()
        .nth(1)
        .map(str::trim)
        .filter(|name| {
            name.len() <= 128
                && !name.starts_with('/')
                && !name.contains("..")
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_./".contains(&c))
                && matches!(name.rsplit('.').next(), Some("ts" | "tsx" | "js" | "jsx"))
        })
        .unwrap_or("Mod");
    let reason = if raw.lines().any(|line| line.trim() == "x Unexpected token") {
        "语法错误 (Unexpected token)"
    } else {
        "打包失败，请检查语法与依赖"
    };
    ("bundle", format!("{file}: {reason}"))
}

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
        bail!("非法的 Mod 名称 `{seg}`");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn prune_stale_disk_caches_keeps_latest_only_and_preserves_similar_prefix_mods() {
        let dir = temp_dir("ewe-catalog-prune");
        let legacy_foo = dir.join("foo-0123456789abcdef.json");
        let old_sdk_foo = disk_cache_path(&dir, "foo", "fedcba9876543210", "aaaaaaaaaaaaaaaa");
        let new_foo = disk_cache_path(&dir, "foo", "fedcba9876543210", "bbbbbbbbbbbbbbbb");
        let sibling_prefix = disk_cache_path(&dir, "foo-bar", "1111111111111111", "bbbbbbbbbbbbbbbb");
        let frame_mod = disk_cache_path(&dir, "frame/settings", "2222222222222222", "bbbbbbbbbbbbbbbb");
        let old_frame = disk_cache_path(&dir, "frame/settings", "3333333333333333", "aaaaaaaaaaaaaaaa");

        for p in [
            &legacy_foo,
            &old_sdk_foo,
            &new_foo,
            &sibling_prefix,
            &frame_mod,
            &old_frame,
        ] {
            fs::write(p, "{}").unwrap();
        }

        prune_stale_disk_caches(&dir, "foo", &new_foo);
        assert!(!legacy_foo.exists(), "legacy cache for same key must be removed");
        assert!(!old_sdk_foo.exists(), "old-sdk cache for same key must be removed");
        assert!(new_foo.is_file(), "latest cache for same key must remain");
        assert!(
            sibling_prefix.is_file(),
            "mod with shared prefix `foo-bar` must not be touched"
        );
        assert!(frame_mod.is_file() && old_frame.is_file());

        prune_stale_disk_caches(&dir, "frame/settings", &frame_mod);
        assert!(!old_frame.exists());
        assert!(frame_mod.is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn web_bundle_disk_cache_uses_atomic_writes_and_keeps_only_latest_bundle_per_mod() {
        let base = temp_dir("ewe-catalog-web-cache");
        let mods_dir = base.join("mods");
        let frame_dir = base.join("frame");
        let cache_dir = base.join("cache");
        fs::create_dir_all(mods_dir.join("demo")).unwrap();
        fs::create_dir_all(&frame_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();

        fs::write(
            mods_dir.join("demo/mod.json"),
            r#"{"id":"mod.local.demo","name":"Demo","version":"0.1.0","build":1,"entry":"index.tsx","capabilities":{"host":["v1.theme.get"]}}"#,
        )
        .unwrap();
        fs::write(
            mods_dir.join("demo/index.tsx"),
            "export const marker = 'v1';\n",
        )
        .unwrap();

        let catalog = ModCatalog::new_web(mods_dir.clone(), frame_dir, cache_dir.clone());
        let first = catalog.get_or_compile("demo").await.unwrap();
        assert!(first.js_code.contains("v1"));
        assert_eq!(first.sdk_fingerprint, sdk_fingerprint());

        let bundles_dir = cache_dir.join("web-bundles");
        let files_v1: Vec<_> = fs::read_dir(&bundles_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files_v1.len(), 1);
        assert_eq!(
            files_v1[0],
            format!("demo-{}-{}.json", first.fingerprint, sdk_fingerprint())
        );

        // 修改源码触发重新编译后，旧指纹缓存必须被清理，仅保留最新 1 份且无残留临时文件
        fs::write(
            mods_dir.join("demo/index.tsx"),
            "export const marker = 'v2';\n",
        )
        .unwrap();
        let second = catalog.get_or_compile("demo").await.unwrap();
        assert_ne!(first.fingerprint, second.fingerprint);
        assert_eq!(second.sdk_fingerprint, sdk_fingerprint());
        assert!(second.js_code.contains("v2"));

        let files_v2: Vec<_> = fs::read_dir(&bundles_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            files_v2.len(),
            1,
            "expected only 1 cached bundle for demo after rebuild, got {files_v2:?}"
        );
        assert_eq!(
            files_v2[0],
            format!("demo-{}-{}.json", second.fingerprint, sdk_fingerprint())
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn web_bundle_disk_cache_rejects_stale_sdk_fingerprint_and_recompiles() {
        let base = temp_dir("ewe-catalog-sdk-invalidation");
        let mods_dir = base.join("mods");
        let frame_dir = base.join("frame");
        let cache_dir = base.join("cache");
        let bundles_dir = cache_dir.join("web-bundles");
        fs::create_dir_all(mods_dir.join("demo")).unwrap();
        fs::create_dir_all(&frame_dir).unwrap();
        fs::create_dir_all(&bundles_dir).unwrap();

        fs::write(
            mods_dir.join("demo/mod.json"),
            r#"{"id":"mod.local.demo","name":"Demo","version":"0.1.0","build":1,"entry":"index.tsx","capabilities":{"host":["v1.theme.get"]}}"#,
        )
        .unwrap();
        fs::write(
            mods_dir.join("demo/index.tsx"),
            "export const marker = 'fresh-build';\n",
        )
        .unwrap();

        let fp = fingerprint_dir(&mods_dir.join("demo")).unwrap();
        let stale_sdk = "0000000000000000";
        assert_ne!(stale_sdk, sdk_fingerprint());

        // 预置历史无 sdkFingerprint 缓存、旧 SDK 缓存，以及当前路径上被篡改 sdkFingerprint 的旧缓存
        let stale_payload = serde_json::json!({
            "key": "demo",
            "modId": "mod.local.demo",
            "name": "Demo",
            "version": "0.1.0",
            "fingerprint": fp,
            "sdkFingerprint": stale_sdk,
            "declaredCaps": {"host": ["v1.theme.get"]},
            "allowedMethods": ["v1.theme.get"],
            "jsCode": "export const marker = 'STALE_OLD_SDK';\n"
        });
        let legacy_file = bundles_dir.join(format!("demo-{fp}.json"));
        let old_sdk_file = disk_cache_path(&bundles_dir, "demo", &fp, stale_sdk);
        let current_file = disk_cache_path(&bundles_dir, "demo", &fp, sdk_fingerprint());
        fs::write(&legacy_file, stale_payload.to_string()).unwrap();
        fs::write(&old_sdk_file, stale_payload.to_string()).unwrap();
        fs::write(&current_file, stale_payload.to_string()).unwrap();

        let catalog = ModCatalog::new_web(mods_dir, frame_dir, cache_dir);
        let built = catalog.get_or_compile("demo").await.unwrap();
        assert_eq!(built.fingerprint, fp);
        assert_eq!(built.sdk_fingerprint, sdk_fingerprint());
        assert!(built.js_code.contains("fresh-build"));
        assert!(!built.js_code.contains("STALE_OLD_SDK"));
        assert_eq!(built.etag(), format!("\"{fp}-{}\"", sdk_fingerprint()));

        // 旧格式与旧 SDK 缓存应被清理，仅保留当前 SDK 指纹对应的缓存文件
        assert!(!legacy_file.exists());
        assert!(!old_sdk_file.exists());
        assert!(current_file.is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn web_watcher_uses_weak_ref_and_releases_catalog_on_drop() {
        let base = temp_dir("ewe-catalog-watcher-drop");
        let mods_dir = base.join("mods");
        let frame_dir = base.join("frame");
        let cache_dir = base.join("cache");
        fs::create_dir_all(mods_dir.join("demo")).unwrap();
        fs::create_dir_all(&frame_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(
            mods_dir.join("demo/mod.json"),
            r#"{"id":"mod.local.demo","name":"Demo","version":"0.1.0","build":1,"entry":"index.tsx","capabilities":{"host":["v1.theme.get"]}}"#,
        )
        .unwrap();
        fs::write(
            mods_dir.join("demo/index.tsx"),
            "export const marker = 'v1';\n",
        )
        .unwrap();

        let catalog = ModCatalog::new_web(mods_dir.clone(), frame_dir, cache_dir);
        let mut reload_rx = catalog.subscribe_reload();
        catalog.start_web_watcher();

        // 后台监听任务只持有 Weak<ModCatalog>，绝不能形成 Arc 引用环
        let weak = Arc::downgrade(&catalog);
        assert_eq!(weak.strong_count(), 1);

        // 验证存活期间文件变更仍能正常触发热重载广播
        fs::write(
            mods_dir.join("demo/index.tsx"),
            "export const marker = 'v2';\n",
        )
        .unwrap();
        let ev = tokio::time::timeout(std::time::Duration::from_secs(3), reload_rx.recv())
            .await
            .expect("watcher should deliver reload event while catalog is alive")
            .unwrap();
        assert_eq!(ev.key, "demo");

        // 丢弃外部唯一强引用后，ModCatalog 与底层 watcher 必须立即释放
        drop(catalog);
        assert!(
            weak.upgrade().is_none(),
            "ModCatalog must drop immediately without Arc cycle leak"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
