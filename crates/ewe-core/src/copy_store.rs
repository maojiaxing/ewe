//! `COPY_SEQ` 副本隔离与按 `props` 哈希拆分的持久化存储（参考 herdr-app `COPY_SEQ` / `store-<hash>.json`）：
//! - 每次挂载 Mod 分配全局唯一 `CopyId`，隔离命令队列与可见状态（`SHOWN_COPIES`）；
//! - 同一 Mod 以不同 `props` 多开时，按规范化 `props` 的 FNV-1a 哈希映射到独立 `store-<hash>.json`；
//! - 所有落盘均采用临时文件 + `rename` 原子替换，防止中途崩溃写坏 JSON。

use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

static COPY_SEQ: AtomicU64 = AtomicU64::new(1);
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CopyId(pub u64);

/// 分配一个全局唯一的 Mod 运行副本 ID。
pub fn next_copy_id() -> CopyId {
    CopyId(COPY_SEQ.fetch_add(1, Ordering::Relaxed))
}

fn write_atomic_inner(path: &Path, content: &[u8], private: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let tmp_name = format!(
        ".{}.tmp-{}-{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed),
    );
    let tmp_path = path.with_file_name(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

/// 原子写文件（同目录带递增序号的临时文件 + `sync_all` + `rename`）。
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    write_atomic_inner(path, content, false)
}

/// 原子写私有敏感文件（Unix 下目录 `0700`、临时文件创建即 `0600` + `sync_all` + `rename`）。
pub fn write_atomic_private(path: &Path, content: &[u8]) -> Result<()> {
    write_atomic_inner(path, content, true)
}

/// 递归规范化 JSON（对 Object 按 key 排序），避免相同 `props` 因键序不同算出不同哈希。
fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut ordered = BTreeMap::new();
            for (k, v) in map {
                ordered.insert(k.clone(), canonical_json(v));
            }
            let mut out = serde_json::Map::new();
            for (k, v) in ordered {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

/// 流式 FNV-1a 64 位哈希器（供单块数据及跨文件目录指纹统一复用）。
#[derive(Debug, Clone, Copy)]
pub struct Fnv1a64(u64);

impl Default for Fnv1a64 {
    fn default() -> Self {
        Self::new()
    }
}

impl Fnv1a64 {
    pub const fn new() -> Self {
        Self(FNV_OFFSET_BASIS)
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }

    pub const fn finish(self) -> u64 {
        self.0
    }
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hasher = Fnv1a64::new();
    hasher.update(bytes);
    hasher.finish()
}

/// 为非空 `props` 计算 16 位十六进制 FNV-1a 哈希；空对象或 `null` 返回 `None`。
pub fn props_hash(props: &Value) -> Option<String> {
    match props {
        Value::Null => None,
        Value::Object(map) if map.is_empty() => None,
        other => {
            let normalized = canonical_json(other);
            let encoded = serde_json::to_vec(&normalized).unwrap_or_default();
            Some(format!("{:016x}", fnv1a64(&encoded)))
        }
    }
}

/// 计算副本专属持久化文件路径：`data/<mod>/store.json` 或 `data/<mod>/store-<hash>.json`。
pub fn copy_store_path(data_dir: &Path, mod_name: &str, props: &Value) -> PathBuf {
    let raw = mod_name.trim().replace(['/', '\\', '\0'], "-");
    let safe_mod = if raw.is_empty() || raw == "." || raw == ".." || raw.starts_with('.') {
        format!("mod-{:016x}", fnv1a64(mod_name.as_bytes()))
    } else {
        raw
    };
    let file_name = match props_hash(props) {
        Some(h) => format!("store-{h}.json"),
        None => "store.json".to_string(),
    };
    data_dir.join("mods-data").join(safe_mod).join(file_name)
}

pub fn backup_corrupt_file(path: &Path) -> Option<PathBuf> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("data");
    let backup = path.with_file_name(format!(
        "{name}.corrupt.{ts}-{}",
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    match fs::rename(path, &backup) {
        Ok(()) => Some(backup),
        Err(_) => None,
    }
}

/// 单个 Mod 副本专属的隔离 KV 存储。
#[derive(Debug)]
pub struct CopyStorage {
    path: PathBuf,
    values: HashMap<String, Value>,
}

impl CopyStorage {
    pub fn open(data_dir: &Path, mod_name: &str, props: &Value) -> Result<Self> {
        let path = copy_store_path(data_dir, mod_name, props);
        let values = if path.exists() {
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("读取副本存储失败: {}", path.display()))?;
            match serde_json::from_str(&raw) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let backup = backup_corrupt_file(&path);
                    log::error!(
                        "[copy-store] 解析 {} 失败 ({err})，已备份至 {:?}",
                        path.display(),
                        backup
                    );
                    HashMap::new()
                }
            }
        } else {
            HashMap::new()
        };
        Ok(Self { path, values })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.values.get(key).cloned()
    }

    pub fn set(&mut self, key: impl Into<String>, value: Value) -> Result<()> {
        self.values.insert(key.into(), value);
        self.flush()
    }

    pub fn remove(&mut self, key: &str) -> Result<Option<Value>> {
        let removed = self.values.remove(key);
        if removed.is_some() {
            self.flush()?;
        }
        Ok(removed)
    }

    pub fn keys(&self) -> Vec<String> {
        let mut ks: Vec<String> = self.values.keys().cloned().collect();
        ks.sort();
        ks
    }

    fn flush(&self) -> Result<()> {
        let body = serde_json::to_vec_pretty(&self.values)?;
        write_atomic(&self.path, &body)
    }
}

/// 副本可见性（`SHOWN_COPIES`）与定向命令队列（`COMMANDS`），防止隐藏副本误收命令。
#[derive(Debug, Default)]
pub struct CopyCommandRouter {
    shown: HashSet<CopyId>,
    queues: HashMap<CopyId, VecDeque<Value>>,
}

impl CopyCommandRouter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_shown(&mut self, copy_id: CopyId, is_shown: bool) {
        if is_shown {
            self.shown.insert(copy_id);
        } else {
            self.shown.remove(&copy_id);
        }
    }

    pub fn is_shown(&self, copy_id: CopyId) -> bool {
        self.shown.contains(&copy_id)
    }

    /// 仅向当前可见的指定副本投递命令。
    pub fn send_to(&mut self, copy_id: CopyId, command: Value) -> bool {
        if !self.shown.contains(&copy_id) {
            return false;
        }
        self.queues.entry(copy_id).or_default().push_back(command);
        true
    }

    /// 广播命令给所有当前可见的副本。
    pub fn broadcast_shown(&mut self, command: Value) -> usize {
        let targets: Vec<CopyId> = self.shown.iter().copied().collect();
        for copy_id in &targets {
            self.queues
                .entry(*copy_id)
                .or_default()
                .push_back(command.clone());
        }
        targets.len()
    }

    /// 拉取该副本队列中的下一条待处理命令（对应 `nextCommand()`）。
    pub fn next_command(&mut self, copy_id: CopyId) -> Option<Value> {
        self.queues.get_mut(&copy_id)?.pop_front()
    }

    pub fn drop_copy(&mut self, copy_id: CopyId) {
        self.shown.remove(&copy_id);
        self.queues.remove(&copy_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn props_hash_is_order_independent() {
        let a = json!({ "projectId": "alpha", "pane": 1 });
        let b = json!({ "pane": 1, "projectId": "alpha" });
        assert_eq!(props_hash(&a), props_hash(&b));
        assert_eq!(props_hash(&json!({})), None);
        assert_eq!(props_hash(&Value::Null), None);
    }

    #[test]
    fn command_router_delivers_only_to_shown_copies() {
        let mut router = CopyCommandRouter::new();
        let c1 = next_copy_id();
        let c2 = next_copy_id();
        router.set_shown(c1, true);
        router.set_shown(c2, false);

        assert!(router.send_to(c1, json!("focus")));
        assert!(!router.send_to(c2, json!("focus")));
        assert_eq!(router.next_command(c1), Some(json!("focus")));
        assert_eq!(router.next_command(c2), None);
    }

    #[test]
    fn copy_store_path_blocks_traversal_and_backs_up_corrupt_json() {
        let base = std::env::temp_dir().join(format!(
            "ewe-copy-store-test-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let escaped = copy_store_path(&base, "..", &Value::Null);
        assert!(escaped.starts_with(base.join("mods-data")));
        assert_ne!(escaped, base.join("store.json"));

        let path = copy_store_path(&base, "conversation", &Value::Null);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{not valid json").unwrap();

        let mut storage = CopyStorage::open(&base, "conversation", &Value::Null).unwrap();
        assert_eq!(storage.get("k"), None);
        let has_backup = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".corrupt."));
        assert!(has_backup, "expected corrupt backup file");

        storage.set("k", json!(1)).unwrap();
        assert_eq!(
            CopyStorage::open(&base, "conversation", &Value::Null)
                .unwrap()
                .get("k"),
            Some(json!(1))
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn write_atomic_handles_concurrent_writers() {
        let base = std::env::temp_dir().join(format!(
            "ewe-atomic-test-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let target = base.join("state.json");
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let p = target.clone();
                std::thread::spawn(move || {
                    for i in 0..20 {
                        write_atomic(&p, format!(r#"{{"t":{t},"i":{i}}}"#).as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let raw = fs::read_to_string(&target).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert!(parsed.is_object());
        let _ = fs::remove_dir_all(&base);
    }
}
