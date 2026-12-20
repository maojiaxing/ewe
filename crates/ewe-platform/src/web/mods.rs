//! Web 端 Mod 编译缓存、权限提取与热重载注册中心：
//! - 复用 `ewe_shell::mods::builder::bundle_mod_dir` 直接编译 `mods/*` 与 `frame/*` 为标准 ESM；
//! - 以目录内容 FNV-1a 指纹作为缓存键（内存 + `cache_dir/web-bundles/` 磁盘缓存），避免重复编译；
//! - 同一份 `approved_host_methods(&declared_caps)` 统一提供给服务端与前端壳层做能力校验；
//! - 通过 `notify` 监听磁盘源码变更，自动失效缓存并向 `/ws` 广播 `v1.mod.reloaded`。

use anyhow::{Context, Result, bail};
use ewe_core::host::approved_host_methods;
use ewe_shell::devtools::Observations;
use ewe_shell::mods::{builder::bundle_mod_dir, sync::fingerprint_dir};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, broadcast};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebModBundle {
    pub key: String,
    pub mod_id: String,
    pub name: String,
    pub version: String,
    pub fingerprint: String,
    pub declared_caps: serde_json::Value,
    pub allowed_methods: Vec<String>,
    pub js_code: String,
    #[serde(skip)]
    pub revision: Option<String>,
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

pub struct WebModRegistry {
    user_mods_dir: PathBuf,
    user_frame_dir: PathBuf,
    /// 监听根目录的规范化路径。macOS FSEvents 事件路径经过 `/var → /private/var` 等符号链接
    /// 规范化，与原始传入路径前缀不一致，匹配事件时必须使用规范形式。
    canonical_mods_dir: Option<PathBuf>,
    canonical_frame_dir: Option<PathBuf>,
    /// 受信任项目的 `.ewe/mods` 叠加根目录（只读、优先级低于 `user_mods_dir`，绝不覆盖同名用户 Mod）。
    extra_mod_roots: Mutex<Vec<PathBuf>>,
    cache_dir: PathBuf,
    entries: Mutex<HashMap<String, Arc<WebModBundle>>>,
    compile_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    reload_tx: broadcast::Sender<ModReloadEvent>,
    _watcher: Mutex<Option<RecommendedWatcher>>,
    observations: Option<Arc<Mutex<Observations>>>,
}

impl WebModRegistry {
    pub fn new(user_mods_dir: PathBuf, user_frame_dir: PathBuf, cache_dir: PathBuf) -> Arc<Self> {
        Self::with_observations(user_mods_dir, user_frame_dir, cache_dir, None)
    }

    pub(super) fn with_observations(
        user_mods_dir: PathBuf,
        user_frame_dir: PathBuf,
        cache_dir: PathBuf,
        observations: Option<Arc<Mutex<Observations>>>,
    ) -> Arc<Self> {
        let (reload_tx, _) = broadcast::channel(64);
        let reg = Arc::new(Self {
            canonical_mods_dir: canonical_existing_dir(&user_mods_dir),
            canonical_frame_dir: canonical_existing_dir(&user_frame_dir),
            user_mods_dir,
            user_frame_dir,
            extra_mod_roots: Mutex::new(Vec::new()),
            cache_dir: cache_dir.join("web-bundles"),
            entries: Mutex::new(HashMap::new()),
            compile_locks: Mutex::new(HashMap::new()),
            reload_tx,
            _watcher: Mutex::new(None),
            observations,
        });
        let _ = fs::create_dir_all(&reg.cache_dir);
        reg
    }

    /// 注册受信任项目的 `.ewe/mods` 叠加目录（不覆盖已有同名用户 Mod）。
    pub fn add_extra_mod_root(&self, dir: PathBuf) {
        let canon = dir.canonicalize().unwrap_or(dir);
        let mut roots = self.extra_mod_roots.lock().unwrap();
        if !roots.contains(&canon) {
            roots.push(canon.clone());
        }
        drop(roots);
        if let Ok(rd) = fs::read_dir(&canon) {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.is_dir() && path.join("mod.json").is_file() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.starts_with('.') && !self.user_mods_dir.join(&name).is_dir() {
                        let _ = self.reload_tx.send(ModReloadEvent {
                            key: name,
                            fingerprint: String::new(),
                        });
                    }
                }
            }
        }
    }

    /// 撤销项目信任时移除叠加目录并立即失效其内存缓存。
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
                    let _ = self.reload_tx.send(ModReloadEvent {
                        key: name,
                        fingerprint: String::new(),
                    });
                }
            }
        }
    }

    pub fn subscribe_reload(&self) -> broadcast::Receiver<ModReloadEvent> {
        self.reload_tx.subscribe()
    }

    /// 校验并返回合法 Mod key 对应的源码目录：
    /// - `"conversation"` -> 优先 `user_mods_dir/conversation`，其次受信任项目 `.ewe/mods/conversation`
    /// - `"frame/settings"` -> `user_frame_dir/settings`
    pub fn resolve_mod_dir(&self, raw_key: &str) -> Result<(String, PathBuf)> {
        let key = raw_key.trim().trim_start_matches('/');
        if key.is_empty() {
            bail!("Mod key 不能为空");
        }
        let (canonical, dir) = if let Some(screen) = key.strip_prefix("frame/") {
            validate_segment(screen)?;
            (format!("frame/{screen}"), self.user_frame_dir.join(screen))
        } else {
            validate_segment(key)?;
            let primary = self.user_mods_dir.join(key);
            if primary.is_dir() && primary.join("mod.json").is_file() {
                (key.to_string(), primary)
            } else {
                let extra = self
                    .extra_mod_roots
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|root| root.join(key))
                    .find(|d| d.is_dir() && d.join("mod.json").is_file());
                (key.to_string(), extra.unwrap_or(primary))
            }
        };
        if !dir.is_dir() || !dir.join("mod.json").is_file() {
            bail!("Mod `{canonical}` 不存在或缺少 mod.json");
        }
        Ok((canonical, dir))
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

    /// 获取或按需编译指定 Mod，优先命中内存与磁盘指纹缓存，并对同一 key 的并发编译去重。
    pub async fn get_or_compile(&self, raw_key: &str) -> Result<Arc<WebModBundle>> {
        let (key, dir) = self.resolve_mod_dir(raw_key)?;
        // 按 key 串行化，等待锁时源码可能已变化，拿到锁后再算指纹。
        let lock = {
            let mut locks = self.compile_locks.lock().unwrap();
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        let fp = fingerprint_dir(&dir).with_context(|| format!("计算 Mod `{key}` 目录指纹失败"))?;
        let revision = self
            .observations
            .as_ref()
            .map(|obs| obs.lock().unwrap().source(&key, &fp));
        if let Some(hit) = self
            .entries
            .lock()
            .unwrap()
            .get(&key)
            .filter(|b| b.fingerprint == fp && b.revision == revision)
            .cloned()
        {
            return Ok(hit);
        }

        // 3. 尝试命中磁盘缓存
        let cache_file = self.disk_cache_path(&key, &fp);
        if cache_file.is_file() {
            if let Ok(raw) = fs::read_to_string(&cache_file) {
                if let Ok(mut cached) = serde_json::from_str::<WebModBundle>(&raw) {
                    if cached.fingerprint == fp && cached.key == key {
                        cached.revision = revision;
                        self.record_build(&cached)?;
                        let arc = Arc::new(cached);
                        self.entries
                            .lock()
                            .unwrap()
                            .insert(key.clone(), arc.clone());
                        return Ok(arc);
                    }
                }
            }
        }

        // 4. 调用跨端 bundle_mod_dir 编译 TSX -> ESM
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
            declared_caps: bundled.declared_caps,
            allowed_methods,
            js_code: bundled.js_code,
            revision,
        });
        self.record_build(&bundle)?;

        // 写回磁盘与内存缓存
        let _ = fs::create_dir_all(&self.cache_dir);
        if let Ok(serialized) = serde_json::to_string(&*bundle) {
            let _ = fs::write(&cache_file, serialized);
        }
        self.entries
            .lock()
            .unwrap()
            .insert(key.clone(), bundle.clone());
        log::info!(
            "[web-mods] 已编译 Mod `{key}` (v{}, fp={}, caps={})",
            bundle.version,
            &fp[..fp.len().min(8)],
            bundle.allowed_methods.len()
        );
        Ok(bundle)
    }

    fn record_build(&self, bundle: &WebModBundle) -> Result<()> {
        if let (Some(obs), Some(rev)) = (&self.observations, &bundle.revision)
            && !obs.lock().unwrap().built(&bundle.key, rev, &bundle.version)
        {
            bail!("Mod 源码在加载期间已变化");
        }
        Ok(())
    }

    /// 主动失效指定 Mod 的内存缓存条目（不依赖文件系统删除事件）。
    pub fn invalidate(&self, key: &str) {
        self.entries.lock().unwrap().remove(key);
    }

    /// 获取某个 Mod 的已批准 RPC 白名单（优先读缓存，否则触发编译）。
    pub async fn allowed_methods_for(&self, key: &str) -> Result<Vec<String>> {
        if let Some(hit) = self.entries.lock().unwrap().get(key).cloned() {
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

    /// 启动文件系统监听，源码变更时自动失效缓存并广播 `v1.mod.reloaded`。
    pub fn start_watcher(self: &Arc<Self>) {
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
            log::warn!("[web-mods] 初始化 Mod 热重载监听器失败，将继续按请求指纹校验");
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
                // 250ms 防抖聚合
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                while let Ok(more) = fs_rx.try_recv() {
                    for p in more {
                        if let Some(k) = reg.key_from_path(&p) {
                            dirty_keys.insert(k);
                        }
                    }
                }
                for key in dirty_keys {
                    let prev_fp = reg
                        .entries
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
                    let _ = reg.reload_tx.send(ModReloadEvent {
                        key,
                        fingerprint: next_fp,
                    });
                }
            }
        });
    }

    fn key_from_path(&self, path: &Path) -> Option<String> {
        // FSEvents（macOS）会把事件路径规范化（如 `/var → /private/var`），
        // 因此同时尝试原始与规范化前缀，两者任意匹配即可。
        let canonical = if path.exists() {
            path.canonicalize().ok()
        } else {
            None
        };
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

    fn disk_cache_path(&self, key: &str, fp: &str) -> PathBuf {
        let safe = key.replace('/', "__");
        self.cache_dir.join(format!("{safe}-{fp}.json"))
    }
}

impl ewe_devtools::ModBuildHook for WebModRegistry {
    fn compile_and_verify<'a>(
        &'a self,
        mod_key: &'a str,
        expected_caps: &'a serde_json::Value,
    ) -> ewe_devtools::BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let bundle = self.get_or_compile(mod_key).await?;
            anyhow::ensure!(
                bundle.declared_caps == *expected_caps,
                "Web Mod `{mod_key}` 权限声明与获准候选不一致"
            );
            Ok(bundle.revision.clone())
        })
    }

    fn invalidate(&self, mod_key: &str) {
        WebModRegistry::invalidate(self, mod_key);
    }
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
    if raw.lines().next().is_some_and(|s| s.contains("入口文件")) {
        return ("manifest", "请检查 mod.json 的入口文件".into());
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

        for key in [
            "navigator",
            "toolbox",
            "tasks",
            "conversation",
            "frame/search",
            "frame/palette",
            "frame/settings",
            "frame/devtools",
        ] {
            let bundle = reg
                .get_or_compile(key)
                .await
                .unwrap_or_else(|e| panic!("web bundle failed for {key}: {e}"));
            assert!(!bundle.js_code.is_empty(), "empty bundle for {key}");
            assert!(!bundle.allowed_methods.is_empty(), "empty caps for {key}");
            // 二次调用应直接命中缓存并保持指纹一致
            let cached = reg.get_or_compile(key).await.unwrap();
            assert_eq!(cached.fingerprint, bundle.fingerprint);
        }

        let _ = fs::remove_dir_all(&cache);
    }
}

/// 若目录存在则返回规范化后的绝对路径，否则返回 `None`。
/// 仅用于事件路径与监听根目录的前缀比对（macOS FSEvents 会规范化符号链接前缀）。
fn canonical_existing_dir(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        path.canonicalize().ok()
    } else {
        None
    }
}
