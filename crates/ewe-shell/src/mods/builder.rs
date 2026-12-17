//! 跨端 Mod 源码构建与权限预审（`mod.json` + `index.tsx` / `index.ts`）：
//! - `bundle_mod_dir`（`feature = "bundler"`）：Desktop 与 Web 共同复用，输出 JS bundle 与声明权限；
//! - `build_mod_dir`（`feature = "nshpkg"`）：在 bundle 基础上本地 Ed25519 自签 `.nshpkg` 供桌面端加载。

#[cfg(feature = "nshpkg")]
use crate::mods::signer::LocalSigner;
use anyhow::{Context, Result, bail};
use nsh_bundler::{AppInfo, BundleOptions, bundle_async, capabilities};
use nsh_core::element::description::SetDescription;
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
pub struct ModManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub entry: Option<String>,
}

/// 解析 Mod 入口文件：优先使用 `mod.json` 声明的 `entry`，
/// 未声明时依次查找 `index.tsx`、`index.ts`。
pub fn resolve_entry(source_dir: &Path, configured: Option<&str>) -> Result<String> {
    if let Some(entry) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        if source_dir.join(entry).is_file() {
            return Ok(entry.to_string());
        }
        bail!("Mod 入口文件 `{entry}` 不存在");
    }
    for candidate in ["index.tsx", "index.ts"] {
        if source_dir.join(candidate).is_file() {
            return Ok(candidate.to_string());
        }
    }
    bail!("Mod 缺少入口文件（需要 `index.tsx` 或 `index.ts`）")
}

/// 跨端通用构建产物（Web 端可直接下发 `js_code`，Desktop 端可继续打包 `.nshpkg`）
pub struct BundledMod {
    pub folder_name: String,
    pub mod_id: String,
    pub mod_name: String,
    pub version: String,
    pub js_code: String,
    pub source_map: Option<String>,
    pub declared_caps: serde_json::Value,
}

#[cfg(feature = "nshpkg")]
#[derive(Debug, Clone)]
pub struct BuiltMod {
    pub folder_name: String,
    pub mod_id: String,
    pub pkg_path: PathBuf,
    pub declared_caps: serde_json::Value,
}

fn stage_for_nsh_bundler(source_dir: &Path, folder_name: &str) -> Result<PathBuf> {
    let stage_dir = std::env::temp_dir().join(format!(
        "ewe-stage-{}-{}",
        folder_name.replace(['/', '\\'], "-"),
        std::process::id()
    ));
    if stage_dir.exists() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    copy_dir_all(source_dir, &stage_dir)?;
    crate::mods::sdk::write_sdk_package(&stage_dir)?;
    let mod_json = stage_dir.join("mod.json");
    if mod_json.exists() && !stage_dir.join("nsh.json").exists() {
        fs::copy(&mod_json, stage_dir.join("nsh.json"))?;
    }
    Ok(stage_dir)
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let s = entry.path();
        let d = dst.join(name);
        if s.is_dir() {
            copy_dir_all(&s, &d)?;
        } else if s.is_file() {
            fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

/// 跨端编译 Mod 为 JS bundle 并提取 capabilities（无 `.nshpkg` 依赖）
pub async fn bundle_mod_dir(
    folder_name: &str,
    source_dir: &Path,
    build_number: u64,
) -> Result<BundledMod> {
    if source_dir.join("Cargo.toml").exists() || source_dir.join("ext").exists() {
        bail!("Mod `{folder_name}` 包含原生 Rust 代码，已被安全策略拒绝");
    }
    let manifest: ModManifest = serde_json::from_str(
        &fs::read_to_string(source_dir.join("mod.json"))
            .with_context(|| format!("读取 {folder_name}/mod.json 失败"))?,
    )?;
    let entry = resolve_entry(source_dir, manifest.entry.as_deref())?;

    let stage_dir = stage_for_nsh_bundler(source_dir, folder_name)?;
    let caps = capabilities(&stage_dir)?;
    let caps_json = caps
        .as_ref()
        .map(|c| c.to_json())
        .unwrap_or(serde_json::Value::Null);

    let mut app = AppInfo::default();
    app.id = Some(manifest.id.clone());
    app.name = Some(manifest.name.clone());
    app.version = Some(manifest.version.clone());
    app.build = Some(build_number);

    let mut opts = BundleOptions::default();
    opts.entry = stage_dir.join(&entry);
    opts.app = app;
    opts.ui_sets = vec![
        SetDescription::from(nsh_base::registry()),
        SetDescription::from(nsh_base::plot::registry()),
    ];

    let bundle_res = bundle_async(&opts).await;
    let _ = fs::remove_dir_all(&stage_dir);
    let bundle = bundle_res
        .map_err(|e| anyhow::anyhow!("打包 Mod `{folder_name}` 失败:\n{}", e.plain))?;

    Ok(BundledMod {
        folder_name: folder_name.to_string(),
        mod_id: manifest.id,
        mod_name: manifest.name,
        version: manifest.version,
        js_code: bundle.code,
        source_map: bundle.source_map,
        declared_caps: caps_json,
    })
}

/// 桌面端签名打包为 `.nshpkg`
#[cfg(feature = "nshpkg")]
pub async fn build_mod_dir(
    folder_name: &str,
    source_dir: &Path,
    out_dir: &Path,
    signer: &LocalSigner,
    build_number: u64,
) -> Result<BuiltMod> {
    let bundled = bundle_mod_dir(folder_name, source_dir, build_number).await?;

    let contents = nsh_package::Contents {
        app: nsh_package::App {
            id: bundled.mod_id.clone(),
            name: bundled.mod_name.clone(),
            version: bundled.version.clone(),
            build: build_number,
        },
        capabilities: (!bundled.declared_caps.is_null()).then(|| bundled.declared_caps.clone()),
        source: bundled.js_code,
        bytecode: None,
        source_map: bundled.source_map,
        assets: Vec::new(),
        min_runtime: Some(nsh_package::RUNTIME_VERSION.to_string()),
    };

    let bytes = nsh_package::build(&contents, &signer.release_key, &signer.release_cert)?;
    fs::create_dir_all(out_dir)?;
    let pkg_path = out_dir.join(format!("{folder_name}-{build_number}.nshpkg"));
    fs::write(&pkg_path, bytes)?;

    Ok(BuiltMod {
        folder_name: bundled.folder_name,
        mod_id: bundled.mod_id,
        pkg_path,
        declared_caps: bundled.declared_caps,
    })
}

#[cfg(all(test, feature = "nshpkg"))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn bundles_and_signs_all_shipped_mods_and_frames() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("ewe-build-test-{}-{nanos}", std::process::id()));
        let keys_dir = base.join("keys");
        let out_dir = base.join("packages");
        let signer = LocalSigner::load_or_init(&keys_dir).unwrap();

        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("defaults");

        let rt = tokio::runtime::Runtime::new().unwrap();
        for (sub, name) in [
            ("mods", "sidebar"),
            ("mods", "right-sidebar"),
            ("mods", "chatbox"),
            ("frame", "search"),
            ("frame", "palette"),
            ("frame", "settings"),
        ] {
            let src = defaults_dir.join(sub).join(name);
            let built = rt
                .block_on(build_mod_dir(name, &src, &out_dir, &signer, 1))
                .unwrap_or_else(|e| panic!("failed to build {sub}/{name}: {e}"));
            assert!(built.pkg_path.is_file(), "missing pkg for {sub}/{name}");
        }

        let _ = fs::remove_dir_all(&base);
    }
}
