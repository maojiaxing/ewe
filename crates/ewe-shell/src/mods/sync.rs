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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    Installed { name: String },
    Upgraded { name: String },
    PreservedEdited { name: String, backup_name: String },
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
    const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET_BASIS;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= b as u64;
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    };

    for rel in files {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        feed(rel_str.as_bytes());
        feed(&[0]);
        let path = dir.join(&rel);
        let bytes = fs::read(&path)
            .with_context(|| format!("读取文件失败: {}", path.display()))?;
        feed(&(bytes.len() as u64).to_le_bytes());
        feed(&bytes);
        feed(&[0xff]);
    }

    Ok(format!("{hash:016x}"))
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
}
