//! 工作区项目级信任闸门（统一管控 `.agents/bots/*.md` 与 `.ewe/mods/*`）。
//!
//! 未经用户显式信任或清单摘要发生变更的项目，仅登记为待确认项，绝不自动注入 `BotStore` 或执行项目扩展代码。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 单个工作区下扫描出的项目级扩展/Bot 摘要（只读元数据，不含敏感内容）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceProjectScan {
    pub root: PathBuf,
    pub digest: String,
    pub bot_files: Vec<String>,
    pub mod_dirs: Vec<String>,
}

impl WorkspaceProjectScan {
    pub fn is_empty(&self) -> bool {
        self.bot_files.is_empty() && self.mod_dirs.is_empty()
    }

    pub fn requested_capabilities(&self) -> Vec<String> {
        let mut caps = Vec::new();
        if !self.bot_files.is_empty() {
            caps.push("bots".to_string());
        }
        if !self.mod_dirs.is_empty() {
            caps.push("mods".to_string());
        }
        caps
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedProjectRecord {
    pub root: PathBuf,
    pub digest: String,
    pub capabilities: BTreeSet<String>,
    pub approved_at: u64,
}

#[derive(Debug, Default)]
pub struct ProjectTrustStore {
    persist_path: Option<PathBuf>,
    trusted: BTreeMap<PathBuf, TrustedProjectRecord>,
    pending_untrusted: BTreeMap<PathBuf, WorkspaceProjectScan>,
}

impl ProjectTrustStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load_or_new(persist_path: impl AsRef<Path>) -> Self {
        let path = persist_path.as_ref().to_path_buf();
        let mut store = Self {
            persist_path: Some(path.clone()),
            trusted: BTreeMap::new(),
            pending_untrusted: BTreeMap::new(),
        };
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(records) = serde_json::from_str::<Vec<TrustedProjectRecord>>(&raw) {
                for rec in records {
                    store.trusted.insert(rec.root.clone(), rec);
                }
            }
        }
        store
    }

    /// 扫描工作区 `.agents/bots/*.md` 与 `.ewe/mods/*`，跳过符号链接，计算确定性内容指纹。
    pub fn scan_workspace(root: &Path) -> Result<WorkspaceProjectScan> {
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut bot_files = Vec::new();
        let mut mod_dirs = Vec::new();
        let mut fingerprint_entries: Vec<(String, Vec<u8>)> = Vec::new();

        // 1. 扫描 `.agents/bots/*.md`
        let bots_dir = canonical_root.join(".agents/bots");
        if let Ok(meta) = fs::symlink_metadata(&bots_dir)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && let Ok(rd) = fs::read_dir(&bots_dir)
        {
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
            entries.sort();
            for path in entries {
                let Ok(m) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if m.file_type().is_symlink() || !m.is_file() {
                    continue;
                }
                if path
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                    && let Ok(bytes) = fs::read(&path)
                {
                    let rel = format!(
                        ".agents/bots/{}",
                        path.file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default()
                    );
                    bot_files.push(rel.clone());
                    fingerprint_entries.push((rel, bytes));
                }
            }
        }

        // 2. 扫描 `.ewe/mods/<name>/mod.json`
        let mods_dir = canonical_root.join(".ewe/mods");
        if let Ok(meta) = fs::symlink_metadata(&mods_dir)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && let Ok(rd) = fs::read_dir(&mods_dir)
        {
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
            entries.sort();
            for dir in entries {
                let Ok(m) = fs::symlink_metadata(&dir) else {
                    continue;
                };
                if m.file_type().is_symlink() || !m.is_dir() {
                    continue;
                }
                let manifest = dir.join("mod.json");
                let Ok(mm) = fs::symlink_metadata(&manifest) else {
                    continue;
                };
                if mm.file_type().is_symlink() || !mm.is_file() {
                    continue;
                }
                if let Ok(bytes) = fs::read(&manifest) {
                    let name = dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                        .to_string();
                    if !name.is_empty() {
                        mod_dirs.push(name.clone());
                        fingerprint_entries.push((format!(".ewe/mods/{name}/mod.json"), bytes));
                    }
                }
            }
        }

        let digest = compute_digest(&fingerprint_entries);
        Ok(WorkspaceProjectScan {
            root: canonical_root,
            digest,
            bot_files,
            mod_dirs,
        })
    }

    /// 检查给定扫描结果是否已获信任（要求路径、能力与当前内容摘要均匹配）。
    pub fn is_trusted(&self, scan: &WorkspaceProjectScan, capability: &str) -> bool {
        self.trusted
            .get(&scan.root)
            .is_some_and(|rec| rec.digest == scan.digest && rec.capabilities.contains(capability))
    }

    /// 登记未信任（或摘要已变更）的工作区项，供宿主可信界面展示确认。
    pub fn record_untrusted(&mut self, scan: WorkspaceProjectScan) {
        if !scan.is_empty() {
            self.pending_untrusted.insert(scan.root.clone(), scan);
        }
    }

    pub fn pending_untrusted(&self) -> Vec<WorkspaceProjectScan> {
        self.pending_untrusted.values().cloned().collect()
    }

    pub fn trusted_records(&self) -> Vec<TrustedProjectRecord> {
        self.trusted.values().cloned().collect()
    }

    /// 仅由宿主可信确认入口调用：批准指定工作区与摘要的能力。
    pub fn approve(
        &mut self,
        root: &Path,
        digest: &str,
        capabilities: impl IntoIterator<Item = String>,
    ) -> Result<TrustedProjectRecord> {
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let approved_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let rec = TrustedProjectRecord {
            root: canonical_root.clone(),
            digest: digest.to_string(),
            capabilities: capabilities.into_iter().collect(),
            approved_at,
        };
        self.trusted.insert(canonical_root.clone(), rec.clone());
        self.pending_untrusted.remove(&canonical_root);
        self.save()?;
        Ok(rec)
    }

    pub fn revoke(&mut self, root: &Path) -> Result<bool> {
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let removed = self.trusted.remove(&canonical_root).is_some();
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    fn save(&self) -> Result<()> {
        let Some(path) = &self.persist_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建信任存储目录失败: {}", parent.display()))?;
        }
        let records: Vec<&TrustedProjectRecord> = self.trusted.values().collect();
        let data = serde_json::to_vec_pretty(&records)?;
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        fs::write(&tmp, &data)
            .with_context(|| format!("写入临时信任文件失败: {}", tmp.display()))?;
        fs::rename(&tmp, path)
            .with_context(|| format!("原子替换信任文件失败: {}", path.display()))?;
        Ok(())
    }
}

/// 确定性双路 64-bit FNV-1a 内容指纹（零外部依赖，用于检测项目扩展文件变更）。
fn compute_digest(entries: &[(String, Vec<u8>)]) -> String {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for (rel, bytes) in entries {
        for &b in rel.as_bytes() {
            h1 ^= u64::from(b);
            h1 = h1.wrapping_mul(0x100000001b3);
            h2 = h2.wrapping_mul(0x100000001b3) ^ u64::from(b);
        }
        h1 ^= 0xff;
        h1 = h1.wrapping_mul(0x100000001b3);
        for &b in bytes {
            h1 ^= u64::from(b);
            h1 = h1.wrapping_mul(0x100000001b3);
            h2 = h2.wrapping_mul(0x100000001b3) ^ u64::from(b);
        }
        h2 ^= 0xfe;
        h2 = h2.wrapping_mul(0x100000001b3);
    }
    format!("fnv128:{h1:016x}{h2:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_workspace_requires_explicit_approval_and_invalidates_on_change() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-trust-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = dir.join("repo");
        fs::create_dir_all(repo.join(".agents/bots")).unwrap();
        fs::create_dir_all(repo.join(".ewe/mods/demo")).unwrap();
        fs::write(repo.join(".agents/bots/custom.md"), "---\nname: c\n---\nhi").unwrap();
        fs::write(
            repo.join(".ewe/mods/demo/mod.json"),
            r#"{"id":"mod.demo","name":"demo","version":"0.1.0","entry":"index.tsx"}"#,
        )
        .unwrap();

        let trust_file = dir.join("state/trusted_projects.json");
        let mut store = ProjectTrustStore::load_or_new(&trust_file);
        let scan = ProjectTrustStore::scan_workspace(&repo).unwrap();
        assert_eq!(scan.bot_files, vec![".agents/bots/custom.md"]);
        assert_eq!(scan.mod_dirs, vec!["demo"]);
        assert!(!store.is_trusted(&scan, "bots"));
        assert!(!store.is_trusted(&scan, "mods"));

        store.record_untrusted(scan.clone());
        assert_eq!(store.pending_untrusted().len(), 1);

        store
            .approve(&scan.root, &scan.digest, vec!["bots".into(), "mods".into()])
            .unwrap();
        assert!(store.is_trusted(&scan, "bots"));
        assert!(store.is_trusted(&scan, "mods"));
        assert!(store.pending_untrusted().is_empty());

        // 重载后仍保持信任
        let reloaded = ProjectTrustStore::load_or_new(&trust_file);
        assert!(reloaded.is_trusted(&scan, "bots"));

        // 仓库文件被修改后摘要变化，旧信任自动失效
        fs::write(
            repo.join(".agents/bots/custom.md"),
            "---\nname: c\n---\ntampered",
        )
        .unwrap();
        let scan2 = ProjectTrustStore::scan_workspace(&repo).unwrap();
        assert_ne!(scan.digest, scan2.digest);
        assert!(!reloaded.is_trusted(&scan2, "bots"));

        let _ = fs::remove_dir_all(&dir);
    }
}
