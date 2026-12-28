//! 工作区项目级信任闸门（统一管控 `.agents/bots/*.md`、`.agents/settings.json` 与 `.ewe/mods/*`）。
//!
//! 未经用户显式信任或清单摘要发生变更的项目，仅登记为待确认项，绝不自动注入 `BotStore`、加载项目级 `modelFamilies` 或执行项目扩展代码。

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
    /// 若存在 `.agents/settings.json`，记录规范化相对路径（纳入 BLAKE3 摘要校验）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_file: Option<String>,
    pub mod_dirs: Vec<String>,
    /// 每个 `.ewe/mods/<name>` 声明的 `capabilities.host` 方法列表，供可信审批界面展示。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mod_capabilities: BTreeMap<String, Vec<String>>,
    /// 单树新格式工作区项目扩展目录（`.ewe/extensions/<name>/extension.json`），独立于旧 `.ewe/mods/`。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extension_dirs: Vec<String>,
    /// 工作区技能定义文件（`.agents/skills/*/SKILL.md`、`.claude/skills/*/SKILL.md`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_files: Vec<String>,
    /// 工作区自定义斜杠命令文件（`.agents/commands/**/*.md`、`.claude/commands/**/*.md`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command_files: Vec<String>,
}

impl WorkspaceProjectScan {
    pub fn is_empty(&self) -> bool {
        self.bot_files.is_empty()
            && self.settings_file.is_none()
            && self.mod_dirs.is_empty()
            && self.extension_dirs.is_empty()
            && self.skill_files.is_empty()
            && self.command_files.is_empty()
    }

    pub fn requested_capabilities(&self) -> Vec<String> {
        let mut caps = Vec::new();
        if !self.bot_files.is_empty() {
            caps.push("bots".to_string());
        }
        if !self.skill_files.is_empty() || !self.command_files.is_empty() {
            caps.push("skills".to_string());
        }
        if self.settings_file.is_some() {
            caps.push("settings".to_string());
        }
        if !self.extension_dirs.is_empty() {
            caps.push("extensions".to_string());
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

    /// 扫描工作区 `.agents/bots/*.md` 与 `.ewe/mods/*`（含全部源码文件，跳过符号链接），计算确定性 BLAKE3 摘要。
    pub fn scan_workspace(root: &Path) -> Result<WorkspaceProjectScan> {
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut bot_files = Vec::new();
        let mut settings_file: Option<String> = None;
        let mut mod_dirs = Vec::new();
        let mut mod_capabilities: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut extension_dirs = Vec::new();
        let mut skill_files = Vec::new();
        let mut command_files = Vec::new();
        let mut fingerprint_entries: Vec<(String, Vec<u8>)> = Vec::new();

        // 0. 扫描 `.agents/settings.json`（跳过符号链接，单文件上限 256 KiB）
        const MAX_SETTINGS_BYTES: usize = 256 * 1024;
        let project_settings = canonical_root.join(".agents/settings.json");
        if let Ok(meta) = fs::symlink_metadata(&project_settings)
            && !meta.file_type().is_symlink()
            && meta.is_file()
            && (meta.len() as usize) <= MAX_SETTINGS_BYTES
            && let Ok(bytes) = fs::read(&project_settings)
            && bytes.len() <= MAX_SETTINGS_BYTES
        {
            let rel = ".agents/settings.json".to_string();
            settings_file = Some(rel.clone());
            fingerprint_entries.push((rel, bytes));
        }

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

        // 2. 扫描 `.ewe/mods/<name>/`（全目录普通文件纳入 BLAKE3 摘要，防止仅篡改 index.tsx 绕过信任校验）
        const MAX_FILES_PER_MOD: usize = 64;
        const MAX_BYTES_PER_MOD: usize = 2 * 1024 * 1024;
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
                let name = dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                if name.is_empty() || name.starts_with('.') {
                    continue;
                }
                if let Ok(manifest_bytes) = fs::read(&manifest) {
                    let host_caps: Vec<String> =
                        serde_json::from_slice::<serde_json::Value>(&manifest_bytes)
                            .ok()
                            .and_then(|v| {
                                v.get("capabilities")
                                    .and_then(|c| c.get("host"))
                                    .and_then(|h| h.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|item| item.as_str().map(str::to_string))
                                            .collect()
                                    })
                            })
                            .unwrap_or_default();
                    let mut collected: Vec<(String, Vec<u8>)> = Vec::new();
                    let mut total_bytes = 0usize;
                    if collect_mod_files_bounded(
                        &dir,
                        &format!(".ewe/mods/{name}"),
                        MAX_FILES_PER_MOD,
                        MAX_BYTES_PER_MOD,
                        &mut total_bytes,
                        &mut collected,
                    ) {
                        mod_dirs.push(name.clone());
                        mod_capabilities.insert(name, host_caps);
                        fingerprint_entries.extend(collected);
                    }
                }
            }
        }

        // 3. 扫描单树工作区扩展 `.ewe/extensions/<name>/`（要求存在 extension.json，全目录普通文件纳入 BLAKE3 摘要；
        //    与旧 `.ewe/mods/` 隔离，旧 `"mods"` 授权绝不自动升级为 `"extensions"`）。
        let extensions_dir = canonical_root.join(".ewe/extensions");
        if let Ok(meta) = fs::symlink_metadata(&extensions_dir)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && let Ok(rd) = fs::read_dir(&extensions_dir)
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
                let manifest = dir.join("extension.json");
                let Ok(mm) = fs::symlink_metadata(&manifest) else {
                    continue;
                };
                if mm.file_type().is_symlink() || !mm.is_file() {
                    continue;
                }
                let name = dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                if name.is_empty() || name.starts_with('.') {
                    continue;
                }
                let mut collected: Vec<(String, Vec<u8>)> = Vec::new();
                let mut total_bytes = 0usize;
                if collect_mod_files_bounded(
                    &dir,
                    &format!(".ewe/extensions/{name}"),
                    MAX_FILES_PER_MOD,
                    MAX_BYTES_PER_MOD,
                    &mut total_bytes,
                    &mut collected,
                ) {
                    extension_dirs.push(name);
                    fingerprint_entries.extend(collected);
                }
            }
        }

        // 4. 扫描工作区 Skills（`.agents/skills/*/SKILL.md`、`.claude/skills/*/SKILL.md`）
        const MAX_SKILL_BYTES: usize = 256 * 1024;
        for rel_root in [".agents/skills", ".claude/skills"] {
            let skills_dir = canonical_root.join(rel_root);
            if let Ok(meta) = fs::symlink_metadata(&skills_dir)
                && !meta.file_type().is_symlink()
                && meta.is_dir()
                && let Ok(rd) = fs::read_dir(&skills_dir)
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
                    let skill_md = dir.join("SKILL.md");
                    if let Ok(sm) = fs::symlink_metadata(&skill_md)
                        && !sm.file_type().is_symlink()
                        && sm.is_file()
                        && (sm.len() as usize) <= MAX_SKILL_BYTES
                        && let Ok(bytes) = fs::read(&skill_md)
                        && bytes.len() <= MAX_SKILL_BYTES
                    {
                        let name = dir
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default();
                        if !name.is_empty() {
                            let rel = format!("{rel_root}/{name}/SKILL.md");
                            skill_files.push(rel.clone());
                            fingerprint_entries.push((rel, bytes));
                        }
                    }
                }
            }
        }

        // 5. 扫描工作区自定义 Commands（`.agents/commands/**/*.md`、`.claude/commands/**/*.md`）
        for rel_root in [".agents/commands", ".claude/commands"] {
            let cmds_dir = canonical_root.join(rel_root);
            if let Ok(meta) = fs::symlink_metadata(&cmds_dir)
                && !meta.file_type().is_symlink()
                && meta.is_dir()
            {
                let mut collected: Vec<(String, Vec<u8>)> = Vec::new();
                let mut total_bytes = 0usize;
                if collect_mod_files_bounded(
                    &cmds_dir,
                    rel_root,
                    128,
                    MAX_BYTES_PER_MOD,
                    &mut total_bytes,
                    &mut collected,
                ) {
                    for (rel, bytes) in collected {
                        if rel.to_ascii_lowercase().ends_with(".md") && bytes.len() <= MAX_SKILL_BYTES
                        {
                            command_files.push(rel.clone());
                            fingerprint_entries.push((rel, bytes));
                        }
                    }
                }
            }
        }

        let digest = compute_digest(&fingerprint_entries);
        Ok(WorkspaceProjectScan {
            root: canonical_root,
            digest,
            bot_files,
            settings_file,
            mod_dirs,
            mod_capabilities,
            extension_dirs,
            skill_files,
            command_files,
        })
    }

    /// 返回当前已获准加载 `"extensions"` 能力的项目 `.ewe/extensions` 目录列表（实时复核当前磁盘摘要未漂移）。
    /// 旧 `"mods"` 授权绝不自动升级为 `"extensions"`。
    pub fn trusted_extension_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for rec in self.trusted.values() {
            if !rec.capabilities.contains("extensions") {
                continue;
            }
            let Ok(scan) = Self::scan_workspace(&rec.root) else {
                continue;
            };
            if scan.digest == rec.digest && !scan.extension_dirs.is_empty() {
                roots.push(rec.root.join(".ewe/extensions"));
            }
        }
        roots
    }

    /// 返回当前已获准加载 `"mods"` 能力的项目 `.ewe/mods` 目录列表（实时复核当前磁盘摘要未漂移）。
    pub fn trusted_mod_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for rec in self.trusted.values() {
            if !rec.capabilities.contains("mods") {
                continue;
            }
            let Ok(scan) = Self::scan_workspace(&rec.root) else {
                continue;
            };
            if scan.digest == rec.digest && !scan.mod_dirs.is_empty() {
                roots.push(rec.root.join(".ewe/mods"));
            }
        }
        roots
    }

    /// 检查给定扫描结果是否已获信任（要求路径、能力与当前内容摘要均匹配）。
    /// 若工作区为外部 Git Worktree，自动解析 `common-dir` 关联主仓库：
    /// 仅当主仓库已获对应能力信任且 Worktree 的 `.agents/` 与 `.ewe/` BLAKE3 摘要与主仓库完全一致时继承信任；
    /// 一旦发生摘要漂移，立即返回 `false` 重新触发受信任审批。
    pub fn is_trusted(&self, scan: &WorkspaceProjectScan, capability: &str) -> bool {
        if self
            .trusted
            .get(&scan.root)
            .is_some_and(|rec| rec.digest == scan.digest && rec.capabilities.contains(capability))
        {
            return true;
        }
        if let Some(main_root) = resolve_git_main_repo_root(&scan.root)
            && main_root != scan.root
            && let Some(main_rec) = self.trusted.get(&main_root)
            && main_rec.capabilities.contains(capability)
            && main_rec.digest == scan.digest
        {
            return true;
        }
        false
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
        crate::copy_store::write_atomic(path, &data)
            .with_context(|| format!("原子写入信任文件失败: {}", path.display()))?;
        Ok(())
    }
}

/// 若 `dir` 是 Git Worktree（`.git` 文件指向 `<main>/.git/worktrees/<name>`），解析其主仓库根目录。
fn resolve_git_main_repo_root(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let raw = fs::read_to_string(&dot_git).ok()?;
    let gitdir_str = raw.trim().strip_prefix("gitdir:")?.trim();
    let gitdir_path = if Path::new(gitdir_str).is_absolute() {
        PathBuf::from(gitdir_str)
    } else {
        dir.join(gitdir_str)
    };
    let canonical_gitdir = gitdir_path.canonicalize().ok()?;
    // `<main>/.git/worktrees/<name>` -> commondir file or parent of `worktrees`
    let commondir_file = canonical_gitdir.join("commondir");
    let common_git_dir = if let Ok(rel_common) = fs::read_to_string(&commondir_file) {
        canonical_gitdir
            .join(rel_common.trim())
            .canonicalize()
            .ok()?
    } else {
        canonical_gitdir.parent()?.parent()?.canonicalize().ok()?
    };
    common_git_dir.parent()?.canonicalize().ok()
}

/// 递归收集项目 Mod 目录下的所有普通文件（跳过符号链接与隐藏/依赖目录，带文件数与总字节上限）。
fn collect_mod_files_bounded(
    dir: &Path,
    prefix: &str,
    max_files: usize,
    max_bytes: usize,
    total_bytes: &mut usize,
    out: &mut Vec<(String, Vec<u8>)>,
) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();
    for path in entries {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') || name == "node_modules" || name == "target" {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            return false;
        }
        let rel = format!("{prefix}/{name}");
        if meta.is_dir() {
            if !collect_mod_files_bounded(&path, &rel, max_files, max_bytes, total_bytes, out) {
                return false;
            }
        } else if meta.is_file() {
            if out.len() >= max_files {
                return false;
            }
            let Ok(bytes) = fs::read(&path) else {
                return false;
            };
            *total_bytes = total_bytes.saturating_add(bytes.len());
            if *total_bytes > max_bytes {
                return false;
            }
            out.push((rel, bytes));
        }
    }
    true
}

/// 确定性 BLAKE3 内容摘要（绑定每个规范化相对路径与精确字节长度及内容）。
fn compute_digest(entries: &[(String, Vec<u8>)]) -> String {
    let mut hasher = blake3::Hasher::new();
    for (rel, bytes) in entries {
        hasher.update(&(rel.len() as u64).to_le_bytes());
        hasher.update(rel.as_bytes());
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    format!("blake3:{}", hasher.finalize().to_hex())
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
            r#"{"id":"mod.demo","name":"demo","version":"0.1.0","entry":"index.tsx","capabilities":{"host":["v1.theme.get"]}}"#,
        )
        .unwrap();
        fs::write(
            repo.join(".ewe/mods/demo/index.tsx"),
            "export default function Demo() { return null; }\n",
        )
        .unwrap();

        let trust_file = dir.join("state/trusted_projects.json");
        let mut store = ProjectTrustStore::load_or_new(&trust_file);
        let scan = ProjectTrustStore::scan_workspace(&repo).unwrap();
        assert!(scan.digest.starts_with("blake3:"));
        assert_eq!(scan.bot_files, vec![".agents/bots/custom.md"]);
        assert_eq!(scan.mod_dirs, vec!["demo"]);
        assert_eq!(
            scan.mod_capabilities.get("demo"),
            Some(&vec!["v1.theme.get".to_string()])
        );
        assert!(!store.is_trusted(&scan, "bots"));
        assert!(!store.is_trusted(&scan, "mods"));
        assert!(store.trusted_mod_roots().is_empty());

        store.record_untrusted(scan.clone());
        assert_eq!(store.pending_untrusted().len(), 1);

        store
            .approve(&scan.root, &scan.digest, vec!["bots".into(), "mods".into()])
            .unwrap();
        assert!(store.is_trusted(&scan, "bots"));
        assert!(store.is_trusted(&scan, "mods"));
        assert!(store.pending_untrusted().is_empty());
        assert_eq!(store.trusted_mod_roots(), vec![scan.root.join(".ewe/mods")]);

        // 重载后仍保持信任
        let reloaded = ProjectTrustStore::load_or_new(&trust_file);
        assert!(reloaded.is_trusted(&scan, "bots"));

        // 仅修改项目 Mod 的 index.tsx（不改 mod.json）也必须使旧信任立即失效
        fs::write(
            repo.join(".ewe/mods/demo/index.tsx"),
            "export default function Demo() { return 'tampered'; }\n",
        )
        .unwrap();
        let scan_mod_tampered = ProjectTrustStore::scan_workspace(&repo).unwrap();
        assert_ne!(scan.digest, scan_mod_tampered.digest);
        assert!(!reloaded.is_trusted(&scan_mod_tampered, "mods"));
        assert!(reloaded.trusted_mod_roots().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_settings_json_requires_trust_and_invalidates_on_tamper() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-trust-settings-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = dir.join("repo");
        fs::create_dir_all(repo.join(".agents")).unwrap();
        fs::write(
            repo.join(".agents/settings.json"),
            r#"{"modelFamilies":{"review":{"effort":"high"}}}"#,
        )
        .unwrap();

        let trust_file = dir.join("state/trusted_projects.json");
        let mut store = ProjectTrustStore::load_or_new(&trust_file);
        let scan = ProjectTrustStore::scan_workspace(&repo).unwrap();
        assert!(!scan.is_empty());
        assert_eq!(scan.settings_file.as_deref(), Some(".agents/settings.json"));
        assert_eq!(scan.requested_capabilities(), vec!["settings".to_string()]);
        assert!(!store.is_trusted(&scan, "settings"));

        store
            .approve(&scan.root, &scan.digest, vec!["settings".into()])
            .unwrap();
        assert!(store.is_trusted(&scan, "settings"));

        fs::write(
            repo.join(".agents/settings.json"),
            r#"{"modelFamilies":{"review":{"profile":"evil","model":"tampered"}}}"#,
        )
        .unwrap();
        let tampered = ProjectTrustStore::scan_workspace(&repo).unwrap();
        assert_ne!(scan.digest, tampered.digest);
        assert!(!store.is_trusted(&tampered, "settings"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_extensions_require_fresh_approval_and_do_not_inherit_legacy_mods_trust() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-trust-ext-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = dir.join("repo");
        fs::create_dir_all(repo.join(".ewe/mods/legacy-one")).unwrap();
        fs::write(
            repo.join(".ewe/mods/legacy-one/mod.json"),
            r#"{"id":"mod.local.legacy-one","name":"legacy-one","version":"0.1.0","entry":"index.tsx"}"#,
        )
        .unwrap();
        fs::write(repo.join(".ewe/mods/legacy-one/index.tsx"), "mount(() => null);").unwrap();
        fs::create_dir_all(repo.join(".ewe/extensions/new-ext")).unwrap();
        fs::write(
            repo.join(".ewe/extensions/new-ext/extension.json"),
            r#"{"id":"mod.local.new-ext","name":"new-ext","version":"0.1.0","entry":"index.tsx"}"#,
        )
        .unwrap();
        fs::write(
            repo.join(".ewe/extensions/new-ext/index.tsx"),
            "export default function NewExt() { return null; }\n",
        )
        .unwrap();

        let trust_file = dir.join("state/trusted_projects.json");
        let mut store = ProjectTrustStore::load_or_new(&trust_file);
        let scan = ProjectTrustStore::scan_workspace(&repo).unwrap();
        assert_eq!(scan.extension_dirs, vec!["new-ext"]);
        assert_eq!(scan.mod_dirs, vec!["legacy-one"]);
        assert!(scan.requested_capabilities().contains(&"extensions".to_string()));

        // Approving legacy "mods" MUST NOT grant "extensions"!
        store
            .approve(&scan.root, &scan.digest, vec!["mods".into()])
            .unwrap();
        assert!(!store.is_trusted(&scan, "extensions"));
        assert!(store.trusted_extension_roots().is_empty());

        // Explicit "extensions" approval grants .ewe/extensions and invalidates on edit.
        store
            .approve(&scan.root, &scan.digest, vec!["extensions".into()])
            .unwrap();
        assert!(store.is_trusted(&scan, "extensions"));
        assert_eq!(
            store.trusted_extension_roots(),
            vec![scan.root.join(".ewe/extensions")]
        );

        fs::write(
            repo.join(".ewe/extensions/new-ext/index.tsx"),
            "export default function Tampered() { return null; }\n",
        )
        .unwrap();
        assert!(store.trusted_extension_roots().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktree_inherits_main_repo_trust_when_digest_matches_and_invalidates_on_drift() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-trust-wt-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let main_repo = dir.join("main-repo");
        let wt_dir = dir.join("external-worktrees/wt-1");
        let git_wt_meta = main_repo.join(".git/worktrees/wt-1");
        fs::create_dir_all(&git_wt_meta).unwrap();
        fs::create_dir_all(main_repo.join(".agents/bots")).unwrap();
        fs::write(main_repo.join(".agents/bots/dev.md"), "# dev bot\n").unwrap();
        fs::write(git_wt_meta.join("commondir"), "../..\n").unwrap();

        fs::create_dir_all(wt_dir.join(".agents/bots")).unwrap();
        fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", git_wt_meta.display()),
        )
        .unwrap();
        fs::write(wt_dir.join(".agents/bots/dev.md"), "# dev bot\n").unwrap();

        let mut store = ProjectTrustStore::load_or_new(dir.join("trusted.json"));
        let main_scan = ProjectTrustStore::scan_workspace(&main_repo).unwrap();
        store
            .approve(&main_scan.root, &main_scan.digest, vec!["bots".into()])
            .unwrap();

        // Clean worktree with matching digest inherits trust automatically
        let wt_scan = ProjectTrustStore::scan_workspace(&wt_dir).unwrap();
        assert_eq!(wt_scan.digest, main_scan.digest);
        assert!(store.is_trusted(&wt_scan, "bots"));

        // Tampering with .agents inside worktree causes digest drift -> immediately untrusted
        fs::write(wt_dir.join(".agents/bots/dev.md"), "# tampered bot\n").unwrap();
        let drifted_scan = ProjectTrustStore::scan_workspace(&wt_dir).unwrap();
        assert_ne!(drifted_scan.digest, main_scan.digest);
        assert!(!store.is_trusted(&drifted_scan, "bots"));

        let _ = fs::remove_dir_all(&dir);
    }
}
