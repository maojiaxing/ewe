//! 单树扩展的候选快照与授权。清单、摘要、编译输入和 Panel 目录都取自同一次读取。

use crate::workspace::PanelMetadata;
use anyhow::{Context, Result, ensure};
use nsh_core::js::{extension_chunk, extension_of_chunk};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const PERMISSION_VERSION: &str = "ewe.extension.full-business.v1";

/// 由宿主指定，绝不从清单推断。排序即同名覆盖顺序（低到高）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExtensionSource {
    Builtin,
    Project,
    User,
}

/// 新权限模型不为缺失字段提供默认值，也不读取旧项目或草稿的能力记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtensionApproval {
    pub source: ExtensionSource,
    pub directory: PathBuf,
    pub digest: String,
    pub permission_version: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub entry: Option<String>,
    pub panel: Option<ExtensionPanel>,
    #[serde(rename = "frameOverlay")]
    pub frame_overlay: Option<bool>,
    #[serde(rename = "build")]
    _legacy_build: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionPanel {
    pub title: Option<String>,
    pub icon: Option<String>,
    pub shortcut: Option<String>,
    pub expandable: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ExtensionSnapshot {
    identity: ExtensionApproval,
    key: String,
    manifest: ExtensionManifest,
    entry: String,
    files: BTreeMap<String, Vec<u8>>,
}

impl ExtensionSnapshot {
    /// `dir` 是单个扩展的目录，不是扩展列表根目录。
    pub fn read(dir: &Path, source: ExtensionSource) -> Result<Self> {
        ensure!(dir.symlink_metadata()?.is_dir(), "扩展目录不能是符号链接");
        let directory = dir.canonicalize()?;
        let name = directory
            .file_name()
            .and_then(|s| s.to_str())
            .context("扩展目录名无效")?;
        crate::draft::validate_name(name)?;
        let (key, prefix) = (name.to_owned(), "mod.local.");

        let files = read_files(&directory)?;
        let bytes = files.get("extension.json").context("缺少 extension.json")?;
        let raw: serde_json::Value =
            serde_json::from_slice(bytes).context("extension.json 格式无效")?;
        ensure!(
            raw.is_object()
                && raw.get("panel").is_none_or(|p| p.is_object())
                && raw.get("entry").is_none_or(|p| p.is_string()),
            "extension.json 和 panel 必须是对象，entry 必须是字符串"
        );
        ensure!(
            raw.get("dependencies").is_none(),
            "请移除 dependencies：首版不支持扩展依赖"
        );
        ensure!(
            raw.get("capabilities").is_none(),
            "请移除 capabilities.host：单树扩展需重新批准完整业务权限"
        );
        // 直接从原始字节解码，以拒绝重复字段，不能用已折叠同名键的 Value。
        let manifest: ExtensionManifest =
            serde_json::from_slice(bytes).context("extension.json 字段无效")?;
        let id = manifest.id.as_str();
        let suffix = id
            .strip_prefix(prefix)
            .with_context(|| format!("扩展 ID `{id}` 不在证书作用域 {prefix}*"))?;
        ensure!(
            extension_of_chunk(&extension_chunk(id)) == Some(id)
                && suffix
                    .split('.')
                    .all(|part| ewe_core::validate_safe_id("扩展 ID", part).is_ok()),
            "非法扩展 ID `{id}`"
        );
        ensure!(
            !manifest.name.trim().is_empty() && !manifest.version.trim().is_empty(),
            "扩展 name 和 version 不能为空"
        );
        let entry = match manifest.entry.as_deref() {
            Some(path) => path.strip_prefix("./").unwrap_or(path),
            None if files.contains_key("index.tsx") => "index.tsx",
            None => "index.ts",
        };
        // 只查找快照中的精确相对路径，绝不按清单提供的路径另行打开文件。
        let code = files
            .get(entry)
            .with_context(|| format!("扩展入口 `{entry}` 必须是目录内的普通文件"))?;
        std::str::from_utf8(code).context("扩展入口必须是 UTF-8")?;
        let mut hasher = blake3::Hasher::new();
        for (path, bytes) in &files {
            for part in [path.as_bytes(), bytes.as_slice()] {
                hasher.update(&(part.len() as u64).to_le_bytes());
                hasher.update(part);
            }
        }
        Ok(Self {
            identity: ExtensionApproval {
                source,
                directory,
                digest: format!("blake3:{}", hasher.finalize().to_hex()),
                permission_version: PERMISSION_VERSION.into(),
            },
            key,
            entry: entry.to_owned(),
            manifest,
            files,
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }
    pub fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }
    pub fn entry(&self) -> &str {
        &self.entry
    }
    pub fn digest(&self) -> &str {
        &self.identity.digest
    }
    pub fn files(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.files
    }
    pub fn source(&self) -> ExtensionSource {
        self.identity.source
    }
    pub fn directory(&self) -> &Path {
        &self.identity.directory
    }

    /// 待批准的精确身份。只能由宿主在用户确认后记录，或从可信发布基线/开发工作树取得。
    pub fn approval(&self) -> ExtensionApproval {
        self.identity.clone()
    }

    /// 即使来源标记为 Builtin，也要与宿主提供的基线一致，不能仅凭目录名称放行。
    pub fn authorize(self, approvals: &[ExtensionApproval]) -> Result<AuthorizedExtension> {
        ensure!(
            approvals.contains(&self.identity),
            "扩展 `{}` 未获当前版本的完整业务权限",
            self.key
        );
        Ok(AuthorizedExtension(self))
    }
}

/// 编译入口只接收此类型；不实现反序列化或可变解引用。
#[derive(Debug, Clone)]
pub struct AuthorizedExtension(ExtensionSnapshot);

impl AuthorizedExtension {
    pub fn snapshot(&self) -> &ExtensionSnapshot {
        &self.0
    }
}

impl std::ops::Deref for AuthorizedExtension {
    type Target = ExtensionSnapshot;
    fn deref(&self) -> &Self::Target {
        self.snapshot()
    }
}

pub(super) fn read_files(root: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    // 与项目扫描共用 64 个文件、2 MiB 上限；空目录也计入遍历预算。
    let mut remaining = 2 * 1024 * 1024usize;
    let mut files = BTreeMap::new();
    let mut seen = HashSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for item in fs::read_dir(dir)? {
            let item = item?;
            let path = item.path();
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("扩展文件名必须是 UTF-8"))?;
            ensure!(
                !name.contains(['\\', ':', '?', '#', '%'])
                    && !name.ends_with(['.', ' '])
                    && !name.chars().any(char::is_control),
                "非法扩展文件名 `{name}`"
            );
            let rel = path
                .strip_prefix(root)?
                .to_str()
                .context("扩展路径必须是 UTF-8")?
                .replace('\\', "/");
            ensure!(
                seen.insert(rel.to_ascii_lowercase()),
                "扩展路径存在大小写别名 `{rel}`"
            );
            ensure!(seen.len() <= 128, "扩展目录条目过多");
            let kind = item.file_type()?;
            ensure!(
                (kind.is_file() || kind.is_dir()) && path.canonicalize()? == path,
                "扩展不允许符号链接或特殊文件 `{rel}`"
            );
            ensure!(
                !name.eq_ignore_ascii_case("Cargo.toml")
                    && !name.eq_ignore_ascii_case("node_modules")
                    && !name.eq_ignore_ascii_case("nsh.json")
                    && !name.eq_ignore_ascii_case("package.json")
                    && !name.eq_ignore_ascii_case("tsconfig.json")
                    && !name.to_ascii_lowercase().ends_with(".rs")
                    && !(kind.is_dir() && name.eq_ignore_ascii_case("ext")),
                "扩展不允许原生 Rust 代码或自定义构建配置 `{rel}`"
            );
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            ensure!(files.len() < 64, "扩展文件数超过 64");
            let mut bytes = Vec::new();
            fs::File::open(path)?
                .take(remaining as u64 + 1)
                .read_to_end(&mut bytes)?;
            remaining = remaining
                .checked_sub(bytes.len())
                .context("扩展源码超过 2 MiB")?;
            files.insert(rel, bytes);
        }
    }
    Ok(files)
}

/// 未批准的候选不参与覆盖或冲突判断。先检查所有同级冲突，再按优先级覆盖，结果与扫描顺序无关。
pub fn select_extensions(
    candidates: impl IntoIterator<Item = ExtensionSnapshot>,
    approvals: &[ExtensionApproval],
) -> Result<BTreeMap<String, AuthorizedExtension>> {
    let mut eligible: Vec<_> = candidates
        .into_iter()
        .filter_map(|candidate| candidate.authorize(approvals).ok())
        .collect();
    eligible.sort_by_key(|ext| ext.source());
    let mut selected = BTreeMap::<String, AuthorizedExtension>::new();
    let mut shipped = HashMap::new();
    let mut keys = HashMap::new();
    let mut ids = HashMap::new();
    for ext in eligible {
        let key = ext.key();
        let id = &ext.manifest().id;
        if ext.source() == ExtensionSource::Builtin {
            shipped.insert(key.to_owned(), ext.digest().to_owned());
        } else if ext.source() == ExtensionSource::User
            && shipped.get(key).is_some_and(|d| d == ext.digest())
        {
            continue; // 同步的默认副本不覆盖项目扩展，也不占用用户优先级。
        }
        ensure!(
            keys.entry(key.to_ascii_lowercase())
                .or_insert_with(|| key.to_owned())
                .as_str()
                == key,
            "扩展键存在大小写别名 `{key}`"
        );
        if let Some((old_id, old_key)) =
            ids.insert(id.to_ascii_lowercase(), (id.clone(), key.to_owned()))
        {
            ensure!(
                old_key == key && old_id == *id,
                "扩展 ID 重复或存在大小写别名 `{old_id}` / `{id}`"
            );
        }
        ensure!(
            selected
                .get(key)
                .is_none_or(|prev| prev.source() != ext.source()),
            "同优先级扩展冲突 `{key}`"
        );
        selected.insert(key.to_owned(), ext);
    }
    Ok(selected)
}

/// 持久化存储用户/启用草稿的单树完整业务权限审批记录（`state_dir/extension_approvals.json`）。
/// 每条记录严格绑定 `(source, canonical_directory, digest, permission_version)`。
#[derive(Debug, Default)]
pub struct ExtensionApprovalStore {
    persist_path: Option<PathBuf>,
    approvals: Vec<ExtensionApproval>,
}

impl ExtensionApprovalStore {
    pub fn load_or_new(persist_path: impl AsRef<Path>) -> Self {
        let path = persist_path.as_ref().to_path_buf();
        let approvals = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<ExtensionApproval>>(&raw).ok())
            .unwrap_or_default();
        Self {
            persist_path: Some(path),
            approvals,
        }
    }

    pub fn approvals(&self) -> Vec<ExtensionApproval> {
        self.approvals.clone()
    }

    pub fn is_approved(&self, approval: &ExtensionApproval) -> bool {
        self.approvals.contains(approval)
    }

    pub fn approve(&mut self, approval: ExtensionApproval) -> Result<()> {
        self.approvals.retain(|existing| {
            !(existing.source == approval.source && existing.directory == approval.directory)
        });
        self.approvals.push(approval);
        self.save()
    }

    pub fn revoke_directory(&mut self, dir: &Path) -> Result<bool> {
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let before = self.approvals.len();
        self.approvals
            .retain(|a| a.directory != canon && a.directory != dir);
        let removed = self.approvals.len() != before;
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
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&self.approvals)?;
        ewe_core::copy_store::write_atomic(path, &bytes)?;
        Ok(())
    }
}

pub fn panel_catalog(
    selected: &BTreeMap<String, AuthorizedExtension>,
) -> HashMap<String, PanelMetadata> {
    selected
        .values()
        .filter_map(|ext| {
            let manifest = ext.manifest();
            let panel = manifest.panel.as_ref()?;
            let id = ext.key().to_owned();
            Some((
                id.clone(),
                PanelMetadata {
                    id,
                    title: panel.title.clone().unwrap_or_else(|| manifest.name.clone()),
                    icon: panel.icon.clone(),
                    shortcut: panel.shortcut.clone(),
                    expandable: panel.expandable.unwrap_or(true),
                },
            ))
        })
        .collect()
}

pub fn frame_screens(selected: &BTreeMap<String, AuthorizedExtension>) -> Vec<String> {
    let mut screens: Vec<String> = selected
        .values()
        .filter(|ext| ext.manifest().frame_overlay == Some(true))
        .map(|ext| ext.key().to_owned())
        .collect();
    screens.sort();
    screens
}

#[cfg(test)]
mod tests {
    use super::*;
    use ExtensionSource::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn fixture(
        root: &Path,
        key: &str,
        id: &str,
        source: ExtensionSource,
    ) -> Result<ExtensionSnapshot> {
        let dir = root.join(key);
        fs::create_dir_all(&dir)?;
        let manifest = json!({"id": id, "name": key, "version":"1.0", "build": 999});
        fs::write(dir.join("extension.json"), manifest.to_string())?;
        fs::write(dir.join("index.ts"), "export default function Panel() {}")?;
        ExtensionSnapshot::read(&dir, source)
    }

    #[test]
    fn manifest_and_entry_are_validated_against_the_snapshot() -> Result<()> {
        let tmp = tempdir()?;
        let snapshot = fixture(tmp.path(), "test", "mod.local.test", User)?;
        assert_eq!(snapshot.entry(), "index.ts");
        let dir = snapshot.directory();
        fs::write(dir.join("index.tsx"), "")?;
        assert_eq!(ExtensionSnapshot::read(dir, User)?.entry(), "index.tsx");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&snapshot.files()["extension.json"])?;
        fs::create_dir(dir.join("src"))?;
        fs::write(dir.join("src/main.tsx"), "")?;
        manifest["entry"] = json!("./src/main.tsx");
        let read = |value: &serde_json::Value| {
            fs::write(dir.join("extension.json"), value.to_string())?;
            ExtensionSnapshot::read(dir, User)
        };
        assert_eq!(read(&manifest)?.entry(), "src/main.tsx");
        for (field, value) in [
            ("entry", json!("../index.ts")),
            ("entry", json!("C:\\index.ts")),
            ("id", json!("ext.local.test")),
            ("id", json!("mod.local.x#1")),
            ("id", json!("mod.local..x")),
            ("id", json!("frame.ewe.test")),
            ("version", json!(" ")),
            ("name", json!("")),
            ("panel", json!([])),
        ] {
            let mut invalid = manifest.clone();
            invalid[field] = value;
            assert!(read(&invalid).is_err(), "{invalid}");
        }
        for (key, value, hint) in [
            ("capabilities", json!({"host":[]}), "capabilities.host"),
            ("dependencies", json!(null), "dependencies"),
        ] {
            let mut invalid = manifest.clone();
            invalid[key] = value;
            assert!(read(&invalid).unwrap_err().to_string().contains(hint));
        }
        Ok(())
    }

    #[test]
    fn approval_binds_source_directory_all_files_and_permission_version() -> Result<()> {
        let tmp = tempdir()?;
        let original = fixture(tmp.path(), "test", "mod.local.test", Project)?;
        let dir = original.directory();
        let grant = original.approval();
        let grants = std::slice::from_ref(&grant);
        let same = |source| ExtensionSnapshot::read(dir, source);
        assert!(same(Project)?.authorize(grants).is_ok());
        assert!(same(User)?.authorize(grants).is_err());
        assert!(same(Builtin)?.authorize(&[]).is_err());
        let copy = fixture(&tmp.path().join("other"), "test", "mod.local.test", Project)?;
        assert_eq!(copy.digest(), original.digest());
        assert!(copy.authorize(grants).is_err());
        let mut old = grant.clone();
        old.permission_version = "v0".into();
        assert!(same(Project)?.authorize(&[old]).is_err());
        let legacy =
            json!({"root":dir, "digest":grant.digest, "capabilities":["mods"], "approvedAt":1});
        assert!(serde_json::from_value::<ExtensionApproval>(legacy).is_err());
        fs::write(dir.join("helper.ts"), "")?;
        assert!(same(Project)?.authorize(grants).is_err());
        fs::remove_file(dir.join("helper.ts"))?;
        fs::write(dir.join("index.ts"), "changed")?;
        assert!(same(Project)?.authorize(grants).is_err());
        fs::write(dir.join("index.ts"), &original.files()["index.ts"])?;
        fs::write(
            dir.join("extension.json"),
            [original.files()["extension.json"].as_slice(), b"\n"].concat(),
        )?;
        assert!(same(Project)?.authorize(grants).is_err());
        let frozen = original.authorize(grants)?;
        assert!(frozen.files()["index.ts"].starts_with(b"export default"));
        Ok(())
    }

    #[test]
    fn selected_panel_and_code_have_the_same_approved_origin() -> Result<()> {
        let tmp = tempdir()?;
        let make = |folder: &str, source| {
            fixture(&tmp.path().join(folder), "tasks", "mod.local.tasks", source)
        };
        let base = make("builtin", Builtin)?;
        let mut project = make("project", Project)?;
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&project.files()["extension.json"])?;
        manifest["panel"] =
            json!({"title":"P","icon":"layers","shortcut":"mod+t","expandable":false});
        fs::write(
            project.directory().join("extension.json"),
            manifest.to_string(),
        )?;
        project = ExtensionSnapshot::read(project.directory(), Project)?;
        let copy = make("user", User)?;
        fs::write(copy.directory().join("index.ts"), "custom")?;
        let custom = ExtensionSnapshot::read(copy.directory(), User)?;
        let grants = [
            base.approval(),
            project.approval(),
            copy.approval(),
            custom.approval(),
        ];
        let candidates = [custom.clone(), project.clone(), base.clone()];
        assert_eq!(
            select_extensions(candidates.clone(), &grants[..1])?["tasks"].source(),
            Builtin
        );
        let fallback = select_extensions(candidates.clone(), &grants[..2])?;
        let synced = select_extensions([base, copy, project], &grants)?;
        for selected in [fallback, synced] {
            assert_eq!(selected["tasks"].source(), Project);
            let panels = panel_catalog(&selected);
            let panel = &panels["tasks"];
            assert_eq!((panel.id.as_str(), panel.title.as_str()), ("tasks", "P"));
            assert_eq!(panel.icon.as_deref(), Some("layers"));
            assert_eq!(panel.shortcut.as_deref(), Some("mod+t"));
            assert!(!panel.expandable);
        }
        let selected = select_extensions(candidates, &grants)?;
        assert_eq!(selected["tasks"].source(), User);
        assert!(panel_catalog(&selected).is_empty());
        Ok(())
    }

    #[test]
    fn frame_overlay_and_conflicts_are_not_resolved_by_scan_order() -> Result<()> {
        let tmp = tempdir()?;
        let settings = fixture(tmp.path(), "settings", "mod.local.settings", Builtin)?;
        assert_eq!(settings.key(), "settings");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&settings.files()["extension.json"])?;
        manifest["frameOverlay"] = json!(true);
        fs::write(
            settings.directory().join("extension.json"),
            manifest.to_string(),
        )?;
        let overlay = ExtensionSnapshot::read(settings.directory(), Builtin)?;
        assert_eq!(overlay.manifest().frame_overlay, Some(true));
        let overlay_grant = overlay.approval();
        let selected = select_extensions([overlay], &[overlay_grant])?;
        assert_eq!(frame_screens(&selected), vec!["settings".to_string()]);
        let a = fixture(tmp.path(), "a", "mod.local.a", Project)?;
        for (key, id, source) in [
            ("a", "mod.local.b", Project),
            ("A", "mod.local.b", User),
            ("b", "mod.local.a", User),
            ("a", "mod.local.A", User),
        ] {
            let other = tempdir()?;
            let b = fixture(other.path(), key, id, source)?;
            let grants = [a.approval(), b.approval()];
            assert!(select_extensions([a.clone(), b.clone()], &grants).is_err());
            assert!(select_extensions([b, a.clone()], &grants).is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_native_code_links_and_oversized_sources() -> Result<()> {
        let tmp = tempdir()?;
        let snapshot = fixture(tmp.path(), "test", "mod.local.test", User)?;
        let dir = snapshot.directory();
        let rejected = || ExtensionSnapshot::read(dir, User).is_err();
        fs::create_dir(dir.join("ext"))?;
        assert!(rejected());
        fs::remove_dir(dir.join("ext"))?;
        fs::write(dir.join("Cargo.toml"), "")?;
        assert!(rejected());
        fs::remove_file(dir.join("Cargo.toml"))?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("index.ts", dir.join("link.ts"))?;
            assert!(rejected());
            fs::remove_file(dir.join("link.ts"))?;
        }
        fs::File::create(dir.join("big"))?.set_len(2 * 1024 * 1024)?;
        assert!(rejected());
        Ok(())
    }
}
