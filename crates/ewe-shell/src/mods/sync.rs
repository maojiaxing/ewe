//! `installed.json` 指纹同步机制（参考 herdr-app `sync_defaults` / `SYNC_NOTES`）：
//! - 对每个官方内置 Mod 目录计算确定性 FNV-1a 64 位内容指纹；
//! - 宿主升级时对比本地目录指纹与 `installed.json` 中记录的上次官方下发指纹（`as_shipped`）：
//!   1. 未被用户修改 -> 静默升级为官方新版；
//!   2. 已被用户/Agent 修改 -> 先重命名为 `<name>-edited` 保留用户改动，再写入官方新版；
//!   3. 官方已废弃且用户未修改 -> 自动清理目录；
//! - `frame/` 跨布局壳层目录每次启动强制重建，保证命令面板与设置页永不损坏。

use anyhow::{Context, Result};
use ewe_core::copy_store::write_atomic;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledRecord {
    pub as_shipped: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstalledManifest {
    pub mods: BTreeMap<String, InstalledRecord>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstalledExtensionsManifest {
    pub extensions: BTreeMap<String, InstalledRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    Installed { name: String },
    Upgraded { name: String },
    PreservedEdited { name: String, backup_name: String },
    ConflictPreserved { name: String },
    UpToDate { name: String },
    PrunedDeprecated { name: String },
    KeptDeprecatedEdited { name: String },
}

#[derive(Debug, Default)]
pub struct SyncReport {
    pub actions: Vec<SyncAction>,
    pub notes: Vec<String>,
}

pub fn fingerprint_dir(dir: &Path) -> Result<String> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort();

    // 逐文件流式更新 FNV-1a，避免把整目录文件拼进单个 Vec<u8> 造成峰值内存飙升。
    let mut hasher = ewe_core::copy_store::Fnv1a64::new();

    for rel in files {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        hasher.update(rel_str.as_bytes());
        hasher.update(&[0]);
        let path = dir.join(&rel);
        let bytes = fs::read(&path)
            .with_context(|| format!("读取文件失败: {}", path.display()))?;
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
        hasher.update(&[0xff]);
    }

    Ok(format!("{:016x}", hasher.finish()))
}

fn collect_files(root: &Path, current: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(current) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_files(root, &path, out)?;
        } else if ft.is_file() {
            let rel = path.strip_prefix(root)?.to_path_buf();
            out.push(rel);
        }
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(name);
        if ft.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if ft.is_file() {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn is_safe_mod_dir_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && name != ".."
}

fn pick_backup_name(user_mods_dir: &Path, name: &str) -> String {
    let base = format!("{name}-edited");
    if !user_mods_dir.join(&base).exists() {
        return base;
    }
    for idx in 2..=999 {
        let candidate = format!("{name}-edited-{idx}");
        if !user_mods_dir.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{name}-edited-backup")
}

pub fn sync_shipped_mods(shipped_mods_dir: &Path, user_mods_dir: &Path) -> Result<SyncReport> {
    fs::create_dir_all(user_mods_dir)?;
    let manifest_path = user_mods_dir.join("installed.json");
    let prev_manifest: InstalledManifest = if manifest_path.exists() {
        serde_json::from_str(&fs::read_to_string(&manifest_path)?).unwrap_or_default()
    } else {
        InstalledManifest::default()
    };

    let mut shipped_names = BTreeMap::new();
    if shipped_mods_dir.is_dir() {
        for entry in fs::read_dir(shipped_mods_dir)? {
            let path = entry?.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    if !name.starts_with('.') {
                        shipped_names.insert(name.to_string(), path);
                    }
                }
            }
        }
    }

    let mut next_manifest = InstalledManifest::default();
    let mut report = SyncReport::default();

    for (name, shipped_dir) in &shipped_names {
        let shipped_fp = fingerprint_dir(shipped_dir)?;
        let target_dir = user_mods_dir.join(name);

        if !target_dir.exists() {
            copy_dir_recursive(shipped_dir, &target_dir)?;
            next_manifest.mods.insert(
                name.clone(),
                InstalledRecord {
                    as_shipped: shipped_fp.clone(),
                    fingerprint: shipped_fp,
                },
            );
            report
                .actions
                .push(SyncAction::Installed { name: name.clone() });
            continue;
        }

        let local_fp = fingerprint_dir(&target_dir)?;
        if local_fp == shipped_fp {
            next_manifest.mods.insert(
                name.clone(),
                InstalledRecord {
                    as_shipped: shipped_fp.clone(),
                    fingerprint: shipped_fp,
                },
            );
            report
                .actions
                .push(SyncAction::UpToDate { name: name.clone() });
            continue;
        }

        let unmodified_since_ship = prev_manifest
            .mods
            .get(name)
            .map(|r| r.as_shipped == local_fp)
            .unwrap_or(false);

        if unmodified_since_ship {
            fs::remove_dir_all(&target_dir)?;
            copy_dir_recursive(shipped_dir, &target_dir)?;
            next_manifest.mods.insert(
                name.clone(),
                InstalledRecord {
                    as_shipped: shipped_fp.clone(),
                    fingerprint: shipped_fp,
                },
            );
            report.notes.push(format!("已静默升级官方 Mod `{name}`"));
            report
                .actions
                .push(SyncAction::Upgraded { name: name.clone() });
        } else {
            let backup_name = pick_backup_name(user_mods_dir, name);
            fs::rename(&target_dir, user_mods_dir.join(&backup_name))?;
            copy_dir_recursive(shipped_dir, &target_dir)?;
            next_manifest.mods.insert(
                name.clone(),
                InstalledRecord {
                    as_shipped: shipped_fp.clone(),
                    fingerprint: shipped_fp,
                },
            );
            report.notes.push(format!(
                "检测到本地修改，已将 `{name}` 备份至 `{backup_name}` 并写入新版"
            ));
            report.actions.push(SyncAction::PreservedEdited {
                name: name.clone(),
                backup_name,
            });
        }
    }

    for (old_name, prev_record) in &prev_manifest.mods {
        if shipped_names.contains_key(old_name) || !is_safe_mod_dir_name(old_name) {
            continue;
        }
        let old_dir = user_mods_dir.join(old_name);
        let Ok(meta) = fs::symlink_metadata(&old_dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let local_fp = fingerprint_dir(&old_dir)?;
        if local_fp == prev_record.as_shipped {
            fs::remove_dir_all(&old_dir)?;
            report
                .notes
                .push(format!("已自动清理废弃的官方 Mod `{old_name}`"));
            report.actions.push(SyncAction::PrunedDeprecated {
                name: old_name.clone(),
            });
        } else {
            report.notes.push(format!(
                "废弃官方 Mod `{old_name}` 包含本地修改，已保留并移出官方同步列表"
            ));
            report.actions.push(SyncAction::KeptDeprecatedEdited {
                name: old_name.clone(),
            });
        }
    }

    let manifest_bytes = serde_json::to_vec_pretty(&next_manifest)?;
    write_atomic(&manifest_path, &manifest_bytes)?;
    Ok(report)
}

/// 按 §3.8 同步单树内置扩展基线（`defaults/extensions/` -> `$XDG_CONFIG_HOME/ewe/extensions/`）：
/// - 使用独立的 `extensions/installed.json`，绝不触碰旧 `~/.config/ewe/mods/`；
/// - 绝不复制 `defaults/app/`；
/// - 已被用户修改的官方同步副本备份至 `<name>-edited`（重复启动幂等，不重复备份）；
/// - 新目录中预先存在且不在 `installed.json` 中的非官方内容绝不覆盖，保留原目录并记录冲突提示。
pub fn sync_shipped_extensions(
    shipped_extensions_dir: &Path,
    user_extensions_dir: &Path,
) -> Result<SyncReport> {
    fs::create_dir_all(user_extensions_dir)?;
    let manifest_path = user_extensions_dir.join("installed.json");
    let prev_manifest: InstalledExtensionsManifest = if manifest_path.exists() {
        serde_json::from_str(&fs::read_to_string(&manifest_path)?).unwrap_or_default()
    } else {
        InstalledExtensionsManifest::default()
    };

    let mut shipped_names = BTreeMap::new();
    if shipped_extensions_dir.is_dir() {
        for entry in fs::read_dir(shipped_extensions_dir)? {
            let path = entry?.path();
            if path.is_dir()
                && let Some(name) = path.file_name().and_then(|s| s.to_str())
                && !name.starts_with('.')
                && name != "app"
                && !name.eq_ignore_ascii_case("frame")
            {
                shipped_names.insert(name.to_string(), path);
            }
        }
    }

    let mut next_manifest = InstalledExtensionsManifest::default();
    let mut report = SyncReport::default();

    for (name, shipped_dir) in &shipped_names {
        let shipped_fp = fingerprint_dir(shipped_dir)?;
        let target_dir = user_extensions_dir.join(name);

        if !target_dir.exists() {
            copy_dir_recursive(shipped_dir, &target_dir)?;
            next_manifest.extensions.insert(
                name.clone(),
                InstalledRecord {
                    as_shipped: shipped_fp.clone(),
                    fingerprint: shipped_fp,
                },
            );
            report
                .actions
                .push(SyncAction::Installed { name: name.clone() });
            continue;
        }

        let local_fp = fingerprint_dir(&target_dir)?;
        if local_fp == shipped_fp {
            next_manifest.extensions.insert(
                name.clone(),
                InstalledRecord {
                    as_shipped: shipped_fp.clone(),
                    fingerprint: shipped_fp,
                },
            );
            report
                .actions
                .push(SyncAction::UpToDate { name: name.clone() });
            continue;
        }

        match prev_manifest.extensions.get(name) {
            Some(prev) if prev.as_shipped == local_fp => {
                fs::remove_dir_all(&target_dir)?;
                copy_dir_recursive(shipped_dir, &target_dir)?;
                next_manifest.extensions.insert(
                    name.clone(),
                    InstalledRecord {
                        as_shipped: shipped_fp.clone(),
                        fingerprint: shipped_fp,
                    },
                );
                report.notes.push(format!("已静默升级官方扩展 `{name}`"));
                report
                    .actions
                    .push(SyncAction::Upgraded { name: name.clone() });
            }
            Some(_) => {
                let backup_name = pick_backup_name(user_extensions_dir, name);
                fs::rename(&target_dir, user_extensions_dir.join(&backup_name))?;
                copy_dir_recursive(shipped_dir, &target_dir)?;
                next_manifest.extensions.insert(
                    name.clone(),
                    InstalledRecord {
                        as_shipped: shipped_fp.clone(),
                        fingerprint: shipped_fp,
                    },
                );
                report.notes.push(format!(
                    "检测到本地修改，已将扩展 `{name}` 备份至 `{backup_name}` 并写入新版"
                ));
                report.actions.push(SyncAction::PreservedEdited {
                    name: name.clone(),
                    backup_name,
                });
            }
            None => {
                // 新目录已存在未受官方清单追踪的非官方内容：严格禁止覆盖，原样保留并报告冲突。
                report.notes.push(format!(
                    "检测到扩展目录 `{name}` 包含既有非官方内容，已保留未覆盖（需人工核对并在批准后加载）"
                ));
                report
                    .actions
                    .push(SyncAction::ConflictPreserved { name: name.clone() });
            }
        }
    }

    for (old_name, prev_record) in &prev_manifest.extensions {
        if shipped_names.contains_key(old_name) || !is_safe_mod_dir_name(old_name) {
            continue;
        }
        let old_dir = user_extensions_dir.join(old_name);
        let Ok(meta) = fs::symlink_metadata(&old_dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let local_fp = fingerprint_dir(&old_dir)?;
        if local_fp == prev_record.as_shipped {
            fs::remove_dir_all(&old_dir)?;
            report
                .notes
                .push(format!("已自动清理废弃的官方扩展 `{old_name}`"));
            report.actions.push(SyncAction::PrunedDeprecated {
                name: old_name.clone(),
            });
        } else {
            report.notes.push(format!(
                "废弃官方扩展 `{old_name}` 包含本地修改，已保留并移出官方同步列表"
            ));
            report.actions.push(SyncAction::KeptDeprecatedEdited {
                name: old_name.clone(),
            });
        }
    }

    let manifest_bytes = serde_json::to_vec_pretty(&next_manifest)?;
    write_atomic(&manifest_path, &manifest_bytes)?;
    Ok(report)
}

/// 只读检查旧 `$XDG_CONFIG_HOME/ewe/mods/` 目录并生成迁移提示（绝不修改或执行旧 `mount()` 代码）。
pub fn inspect_legacy_mods_dir(legacy_mods_dir: &Path) -> Vec<String> {
    if !legacy_mods_dir.is_dir() {
        return Vec::new();
    }
    let prev_manifest: InstalledManifest = fs::read_to_string(legacy_mods_dir.join("installed.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let mut custom_or_edited = Vec::new();
    if let Ok(entries) = fs::read_dir(legacy_mods_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let unmodified_shipped = prev_manifest
                .mods
                .get(name)
                .and_then(|rec| fingerprint_dir(&path).ok().map(|fp| fp == rec.as_shipped))
                .unwrap_or(false);
            if !unmodified_shipped {
                custom_or_edited.push(name.to_string());
            }
        }
    }
    custom_or_edited.sort();
    let mut notes = vec![format!(
        "检测到旧版 Mod 目录 {}（已只读保留，不再自动执行旧 mount() 代码）",
        legacy_mods_dir.display()
    )];
    if !custom_or_edited.is_empty() {
        notes.push(format!(
            "旧版 mods/ 中存在自定义或已修改目录 {:?}：如需继续使用，请改为 export default 组件与 extension.json，迁入 extensions/ 并完成审批",
            custom_or_edited
        ));
    }
    notes
}

pub fn rebuild_frame_dir(shipped_frame_dir: &Path, user_frame_dir: &Path) -> Result<Vec<String>> {
    if user_frame_dir.exists() {
        fs::remove_dir_all(user_frame_dir)?;
    }
    fs::create_dir_all(user_frame_dir)?;
    let mut rebuilt = Vec::new();
    if shipped_frame_dir.is_dir() {
        for entry in fs::read_dir(shipped_frame_dir)? {
            let path = entry?.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    if !name.starts_with('.') {
                        copy_dir_recursive(&path, &user_frame_dir.join(name))?;
                        rebuilt.push(name.to_string());
                    }
                }
            }
        }
    }
    rebuilt.sort();
    Ok(rebuilt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_user_edited_mod_and_upgrades_unmodified() {
        let base = std::env::temp_dir().join(format!("ewe-mod-sync-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let shipped = base.join("shipped");
        let user = base.join("user");

        fs::create_dir_all(shipped.join("navigator")).unwrap();
        fs::create_dir_all(shipped.join("conversation")).unwrap();
        fs::write(shipped.join("navigator/index.tsx"), "v1").unwrap();
        fs::write(shipped.join("conversation/index.tsx"), "v1").unwrap();

        let r1 = sync_shipped_mods(&shipped, &user).unwrap();
        assert_eq!(r1.actions.len(), 2);

        fs::write(user.join("navigator/index.tsx"), "user-custom").unwrap();
        fs::write(shipped.join("navigator/index.tsx"), "v2").unwrap();
        fs::write(shipped.join("conversation/index.tsx"), "v2").unwrap();

        let r2 = sync_shipped_mods(&shipped, &user).unwrap();
        assert!(r2.actions.contains(&SyncAction::Upgraded {
            name: "conversation".into()
        }));
        assert!(r2.actions.contains(&SyncAction::PreservedEdited {
            name: "navigator".into(),
            backup_name: "navigator-edited".into(),
        }));
        assert_eq!(
            fs::read_to_string(user.join("navigator-edited/index.tsx")).unwrap(),
            "user-custom"
        );
        assert_eq!(
            fs::read_to_string(user.join("navigator/index.tsx")).unwrap(),
            "v2"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sync_shipped_extensions_preserves_conflicts_and_edits_idempotently() {
        let base = std::env::temp_dir().join(format!(
            "ewe-ext-sync-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let shipped = base.join("shipped");
        let user = base.join("user");
        fs::create_dir_all(shipped.join("navigator")).unwrap();
        fs::create_dir_all(shipped.join("tasks")).unwrap();
        fs::create_dir_all(shipped.join("conversation")).unwrap();
        fs::write(shipped.join("navigator/index.tsx"), "export default () => 1;").unwrap();
        fs::write(shipped.join("tasks/index.tsx"), "export default () => 1;").unwrap();
        fs::write(shipped.join("conversation/index.tsx"), "export default () => 1;").unwrap();

        // Pre-existing unofficial content in extensions/tasks MUST NOT be overwritten!
        fs::create_dir_all(user.join("tasks")).unwrap();
        fs::write(user.join("tasks/index.tsx"), "// unofficial custom tasks").unwrap();

        let r1 = sync_shipped_extensions(&shipped, &user).unwrap();
        assert!(r1.actions.contains(&SyncAction::Installed {
            name: "navigator".into()
        }));
        assert!(r1.actions.contains(&SyncAction::ConflictPreserved {
            name: "tasks".into()
        }));
        assert_eq!(
            fs::read_to_string(user.join("tasks/index.tsx")).unwrap(),
            "// unofficial custom tasks"
        );

        // User edits previously synced navigator; shipped updates navigator & conversation.
        fs::write(user.join("navigator/index.tsx"), "// user edit").unwrap();
        fs::write(shipped.join("navigator/index.tsx"), "export default () => 2;").unwrap();
        fs::write(shipped.join("conversation/index.tsx"), "export default () => 2;").unwrap();

        let r2 = sync_shipped_extensions(&shipped, &user).unwrap();
        assert!(r2.actions.contains(&SyncAction::Upgraded {
            name: "conversation".into()
        }));
        assert!(r2.actions.contains(&SyncAction::PreservedEdited {
            name: "navigator".into(),
            backup_name: "navigator-edited".into(),
        }));
        assert!(r2.actions.contains(&SyncAction::ConflictPreserved {
            name: "tasks".into()
        }));

        // Repeated boot is completely idempotent: no duplicate -edited backups, conflict untouched.
        let r3 = sync_shipped_extensions(&shipped, &user).unwrap();
        assert!(r3.actions.contains(&SyncAction::UpToDate {
            name: "navigator".into()
        }));
        assert!(r3.actions.contains(&SyncAction::ConflictPreserved {
            name: "tasks".into()
        }));
        assert!(!user.join("navigator-edited-2").exists());
        assert_eq!(
            fs::read_to_string(user.join("tasks/index.tsx")).unwrap(),
            "// unofficial custom tasks"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
