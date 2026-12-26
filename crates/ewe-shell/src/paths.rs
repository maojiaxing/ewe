//! 遵循 XDG Base Directory 规范的 `ewe` 目录解析与默认配置种子初始化。
//!
//! 目录职责划分：
//! - **Config** (`$XDG_CONFIG_HOME/ewe`，默认 `~/.config/ewe`)：
//!   用户可编辑配置（`settings.json`、`keys.json`、`layouts/`、`themes/`、`mods/`、`ewe.d.ts`）。
//! - **Data** (`$XDG_DATA_HOME/ewe`，默认 `~/.local/share/ewe`)：
//!   持久化应用数据（`frame/`、`mods-data/` CopyStore、`keys/` 本机签名密钥）。
//! - **State** (`$XDG_STATE_HOME/ewe`，默认 `~/.local/state/ewe`)：
//!   跨会话保留的运行状态（`layouts/<name>.json` 交互点击状态）。
//! - **Cache** (`$XDG_CACHE_HOME/ewe`，默认 `~/.cache/ewe`)：
//!   可随时清理重建的派生缓存（`packages/` 本地编译打包的 Mod 产物）。

use anyhow::{Context, Result};
use ewe_core::copy_store::write_atomic;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const APP_DIR_NAME: &str = "ewe";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EwePaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl EwePaths {
    /// 按 XDG Base Directory 规范从当前环境变量解析四个基础目录。
    pub fn resolve() -> Self {
        Self::resolve_with_env(|key| env::var(key).ok())
    }

    /// 供测试或自定义环境注入使用的确定性解析入口。
    pub fn resolve_with_env<F>(get_env: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let home = resolve_home(&get_env);

        let config_base =
            xdg_abs_dir(&get_env, "XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let data_base = xdg_abs_dir(&get_env, "XDG_DATA_HOME")
            .unwrap_or_else(|| home.join(".local").join("share"));
        let state_base = xdg_abs_dir(&get_env, "XDG_STATE_HOME")
            .unwrap_or_else(|| home.join(".local").join("state"));
        let cache_base =
            xdg_abs_dir(&get_env, "XDG_CACHE_HOME").unwrap_or_else(|| home.join(".cache"));

        Self {
            config_dir: config_base.join(APP_DIR_NAME),
            data_dir: data_base.join(APP_DIR_NAME),
            state_dir: state_base.join(APP_DIR_NAME),
            cache_dir: cache_base.join(APP_DIR_NAME),
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.config_dir,
            &self.data_dir,
            &self.state_dir,
            &self.cache_dir,
        ] {
            fs::create_dir_all(dir)
                .with_context(|| format!("创建 XDG 目录失败: {}", dir.display()))?;
        }
        Ok(())
    }

    pub fn layouts_dir(&self) -> PathBuf {
        self.config_dir.join("layouts")
    }

    pub fn themes_dir(&self) -> PathBuf {
        self.config_dir.join("themes")
    }

    pub fn mods_dir(&self) -> PathBuf {
        self.config_dir.join("mods")
    }

    pub fn extensions_dir(&self) -> PathBuf {
        self.config_dir.join("extensions")
    }

    pub fn settings_path(&self) -> PathBuf {
        self.config_dir.join("settings.json")
    }

    pub fn keys_path(&self) -> PathBuf {
        self.config_dir.join("keys.json")
    }

    pub fn frame_dir(&self) -> PathBuf {
        self.data_dir.join("frame")
    }

    pub fn mods_data_dir(&self) -> PathBuf {
        self.data_dir.join("mods-data")
    }

    pub fn signer_keys_dir(&self) -> PathBuf {
        self.data_dir.join("keys")
    }

    pub fn layout_state_dir(&self) -> PathBuf {
        self.state_dir.join("layouts")
    }

    pub fn packages_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("packages")
    }
}

fn xdg_abs_dir<F>(get_env: &F, key: &str) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let raw = get_env(key)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    // 遵循 XDG Base Directory 规范：相对路径视为无效，回退默认值
    if path.is_absolute() { Some(path) } else { None }
}

fn resolve_home<F>(get_env: &F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(home) = get_env("HOME").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(home);
    }
    if let Some(profile) = get_env("USERPROFILE").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(profile);
    }
    if let (Some(drive), Some(path)) = (get_env("HOMEDRIVE"), get_env("HOMEPATH")) {
        let combined = format!("{drive}{path}");
        if !combined.trim().is_empty() {
            return PathBuf::from(combined);
        }
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// 将只读的出厂默认配置目录（如 `./defaults`）中的基础配置同步到用户 XDG `config_dir`：
/// - 绝不修改 `shipped_dir`；
/// - 缺失文件自动补齐；已被用户修改的文件保持不动；
/// - 未被用户修改（与 `.shipped-config.json` 中上次下发指纹一致）的官方配置自动静默升级为新版；
/// - 若检测到旧版实验性 Demo 遗留配置（引用已移除的 `tabbar`/`statusbar`/`workspace`/`inspector`/`focus`），自动平滑升级为新版默认配置。
pub fn seed_config_from_defaults(shipped_dir: &Path, config_dir: &Path) -> Result<()> {
    fs::create_dir_all(config_dir)?;

    if shipped_dir == config_dir || !shipped_dir.is_dir() {
        return Ok(());
    }

    let manifest_path = config_dir.join(".shipped-config.json");
    let prev_manifest: BTreeMap<String, String> = fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let mut next_manifest = BTreeMap::new();

    sync_config_file(
        "settings.json",
        &shipped_dir.join("settings.json"),
        &config_dir.join("settings.json"),
        &prev_manifest,
        &mut next_manifest,
        is_legacy_demo_settings,
        "[config-migrate] 检测到旧版实验性 settings.json，已升级为新版默认配置",
    )?;
    sync_config_file(
        "keys.json",
        &shipped_dir.join("keys.json"),
        &config_dir.join("keys.json"),
        &prev_manifest,
        &mut next_manifest,
        is_legacy_demo_keys,
        "[config-migrate] 检测到旧版实验性 keys.json，已升级为新版快捷键配置",
    )?;

    for sub in ["layouts", "themes"] {
        let src_dir = shipped_dir.join(sub);
        let dst_dir = config_dir.join(sub);
        if !src_dir.is_dir() {
            continue;
        }
        fs::create_dir_all(&dst_dir)?;

        if sub == "layouts" {
            migrate_legacy_demo_layouts(&src_dir, &dst_dir)?;
        }

        for entry in fs::read_dir(&src_dir)? {
            let path = entry?.path();
            if path.is_file()
                && path.extension().and_then(|s| s.to_str()) == Some("json")
                && let Some(name) = path.file_name().and_then(|s| s.to_str())
            {
                let key = format!("{sub}/{name}");
                let dst = dst_dir.join(name);
                sync_config_file(
                    &key,
                    &path,
                    &dst,
                    &prev_manifest,
                    &mut next_manifest,
                    |_| false,
                    "",
                )?;
            }
        }
    }

    if !next_manifest.is_empty() && next_manifest != prev_manifest {
        let bytes = serde_json::to_vec_pretty(&next_manifest)?;
        write_atomic(&manifest_path, &bytes)?;
    }

    Ok(())
}

fn fnv1a_hex(bytes: &[u8]) -> String {
    format!("{:016x}", ewe_core::copy_store::fnv1a64(bytes))
}

fn sync_config_file(
    key: &str,
    src: &Path,
    dst: &Path,
    prev_manifest: &BTreeMap<String, String>,
    next_manifest: &mut BTreeMap<String, String>,
    is_legacy: fn(&Path) -> bool,
    legacy_msg: &str,
) -> Result<()> {
    if !src.is_file() {
        return Ok(());
    }
    let src_bytes = fs::read(src)
        .with_context(|| format!("读取默认配置文件失败: {}", src.display()))?;
    let shipped_fp = fnv1a_hex(&src_bytes);

    let should_write = if !dst.exists() {
        true
    } else if is_legacy(dst) {
        if !legacy_msg.is_empty() {
            log::info!("{legacy_msg}");
        }
        true
    } else if let Some(prev_fp) = prev_manifest.get(key) {
        let local_fp = fs::read(dst).map(|b| fnv1a_hex(&b)).ok();
        local_fp.as_deref() == Some(prev_fp.as_str()) && *prev_fp != shipped_fp
    } else {
        false
    };

    if should_write {
        fs::write(dst, &src_bytes).with_context(|| {
            format!(
                "同步默认配置文件失败: {} -> {}",
                src.display(),
                dst.display()
            )
        })?;
        if dst.exists() && prev_manifest.contains_key(key) {
            log::info!("[config-sync] 已静默升级官方默认配置 `{key}`");
        }
        next_manifest.insert(key.to_string(), shipped_fp);
    } else if let Some(prev_fp) = prev_manifest.get(key) {
        next_manifest.insert(key.to_string(), prev_fp.clone());
    } else if fs::read(dst).is_ok_and(|b| fnv1a_hex(&b) == shipped_fp) {
        next_manifest.insert(key.to_string(), shipped_fp);
    }

    Ok(())
}

const REMOVED_DEMO_MODS: &[&str] = &[
    "tabbar",
    "statusbar",
    "workspace",
    "inspector",
    "studio-topbar",
    "studio-statusbar",
    "context",
];

fn json_references_removed_demo_mods(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::Object(map) => {
            if let Some(m) = map.get("mod").and_then(|v| v.as_str()) {
                if REMOVED_DEMO_MODS.contains(&m) {
                    return true;
                }
            }
            map.values().any(json_references_removed_demo_mods)
        }
        serde_json::Value::Array(arr) => arr.iter().any(json_references_removed_demo_mods),
        _ => false,
    }
}

fn layout_file_uses_removed_demo_mods(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    json_references_removed_demo_mods(&val)
}

fn migrate_legacy_demo_layouts(src_dir: &Path, dst_dir: &Path) -> Result<()> {
    for legacy_name in ["focus.json", "studio.json"] {
        let legacy_dst = dst_dir.join(legacy_name);
        if legacy_dst.is_file()
            && !src_dir.join(legacy_name).exists()
            && layout_file_uses_removed_demo_mods(&legacy_dst)
        {
            let _ = fs::remove_file(&legacy_dst);
            log::info!("[config-migrate] 已清理旧版布局 {legacy_name}");
        }
    }

    let main_src = src_dir.join("main.json");
    let main_dst = dst_dir.join("main.json");
    if main_src.is_file() && main_dst.is_file() && layout_file_uses_removed_demo_mods(&main_dst) {
        fs::copy(&main_src, &main_dst).with_context(|| {
            format!(
                "迁移旧版实验性布局失败: {} -> {}",
                main_src.display(),
                main_dst.display()
            )
        })?;
        log::info!("[config-migrate] 检测到旧版实验性 main.json，已升级为默认双栏布局");
    }
    Ok(())
}

fn is_legacy_demo_keys(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    let Some(global) = val.get("global").and_then(|v| v.as_object()) else {
        return false;
    };
    global.values().any(|target| {
        let s = target.to_string();
        s.contains("\"workspace-a\"")
            || s.contains("\"workspace-b\"")
            || (s.contains("\"layout.switch\"") && s.contains("\"focus\""))
    })
}

fn is_legacy_demo_settings(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    if val
        .get("default_layout")
        .and_then(|v| v.as_str())
        .is_some_and(|l| l == "studio")
    {
        return true;
    }
    let Some(layouts) = val.get("layouts").and_then(|v| v.as_object()) else {
        return false;
    };
    let has_demo_focus = layouts
        .get("focus")
        .and_then(|v| v.get("dimUnfocused"))
        .is_some();
    let has_demo_density = layouts.get("main").and_then(|v| v.get("density")).is_some();
    has_demo_focus && has_demo_density
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolves_xdg_defaults_from_home() {
        let home = if cfg!(windows) {
            r"C:\Users\alice"
        } else {
            "/home/alice"
        };
        let env_map = HashMap::from([("HOME", home)]);
        let paths = EwePaths::resolve_with_env(|k| env_map.get(k).map(|v| (*v).to_string()));
        let home_pb = PathBuf::from(home);
        assert_eq!(paths.config_dir, home_pb.join(".config").join("ewe"));
        assert_eq!(
            paths.data_dir,
            home_pb.join(".local").join("share").join("ewe")
        );
        assert_eq!(
            paths.state_dir,
            home_pb.join(".local").join("state").join("ewe")
        );
        assert_eq!(paths.cache_dir, home_pb.join(".cache").join("ewe"));
    }

    #[test]
    fn honors_absolute_xdg_env_vars_and_ignores_relative_ones() {
        let (home, cfg, state, cache) = if cfg!(windows) {
            (
                r"C:\Users\alice",
                r"D:\xdg\config",
                r"D:\xdg\state",
                r"D:\xdg\cache",
            )
        } else {
            (
                "/home/alice",
                "/opt/xdg/config",
                "/opt/xdg/state",
                "/opt/xdg/cache",
            )
        };
        let env_map = HashMap::from([
            ("HOME", home),
            ("XDG_CONFIG_HOME", cfg),
            ("XDG_DATA_HOME", "relative/data"),
            ("XDG_STATE_HOME", state),
            ("XDG_CACHE_HOME", cache),
        ]);
        let paths = EwePaths::resolve_with_env(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(paths.config_dir, PathBuf::from(cfg).join("ewe"));
        assert_eq!(
            paths.data_dir,
            PathBuf::from(home).join(".local").join("share").join("ewe")
        );
        assert_eq!(paths.state_dir, PathBuf::from(state).join("ewe"));
        assert_eq!(paths.cache_dir, PathBuf::from(cache).join("ewe"));
    }

    #[test]
    fn seeds_missing_defaults_without_overwriting_user_config() {
        let shipped = temp_dir("ewe-shipped");
        let config = temp_dir("ewe-config");

        fs::create_dir_all(shipped.join("layouts")).unwrap();
        fs::create_dir_all(shipped.join("themes")).unwrap();
        fs::create_dir_all(shipped.join("app")).unwrap();
        fs::write(shipped.join("app").join("index.tsx"), "// fixed shell").unwrap();
        fs::write(shipped.join("settings.json"), r#"{"appearance":"light"}"#).unwrap();
        fs::write(shipped.join("keys.json"), r#"{"global":{}}"#).unwrap();
        fs::write(
            shipped.join("layouts").join("main.json"),
            r#"{"name":"main"}"#,
        )
        .unwrap();
        fs::write(
            shipped.join("themes").join("light.json"),
            r##"{"background":"#fcfcfb"}"##,
        )
        .unwrap();

        // 预先写入用户的自定义 settings.json
        fs::write(config.join("settings.json"), r#"{"appearance":"dark"}"#).unwrap();

        seed_config_from_defaults(&shipped, &config).unwrap();

        assert_eq!(
            fs::read_to_string(config.join("settings.json")).unwrap(),
            r#"{"appearance":"dark"}"#
        );
        assert!(config.join("keys.json").is_file());
        assert!(config.join("layouts").join("main.json").is_file());
        assert!(config.join("themes").join("light.json").is_file());
        assert!(!config.join("app").exists());

        let _ = fs::remove_dir_all(&shipped);
        let _ = fs::remove_dir_all(&config);
    }

    #[test]
    fn migrates_legacy_experimental_demo_configs_to_new_defaults() {
        let shipped = temp_dir("ewe-shipped-mig");
        let config = temp_dir("ewe-config-mig");

        fs::create_dir_all(shipped.join("layouts")).unwrap();
        fs::create_dir_all(config.join("layouts")).unwrap();

        fs::write(
            shipped.join("settings.json"),
            r#"{"appearance":"dark","layouts":{"main":{"compactNavigator":false}}}"#,
        )
        .unwrap();
        fs::write(
            shipped.join("keys.json"),
            r#"{"global":{"mod+k":["frame.open",{"screen":"search"}]}}"#,
        )
        .unwrap();
        fs::write(
            shipped.join("layouts/main.json"),
            r#"{"name":"main","root":{"type":"row","id":"root-row","children":[{"type":"block","id":"navigator","content":{"mod":"navigator"}},{"type":"block","id":"conversation","content":{"mod":"conversation"}}]}}"#,
        )
        .unwrap();

        // 模拟用户目录中残留的旧版实验性 demo 配置
        fs::write(
            config.join("settings.json"),
            r#"{"appearance":"light","layouts":{"focus":{"dimUnfocused":true},"main":{"density":"tight"}}}"#,
        )
        .unwrap();
        fs::write(
            config.join("keys.json"),
            r#"{"global":{"mod+1":["stack.select",{"stackId":"main-stack","blockId":"workspace-a"}]}}"#,
        )
        .unwrap();
        fs::write(
            config.join("layouts/main.json"),
            r#"{"name":"main","root":{"type":"column","id":"root-col","children":[{"type":"block","id":"topbar","content":{"mod":"tabbar"}},{"type":"block","id":"ws","content":{"mod":"workspace"}}]}}"#,
        )
        .unwrap();
        fs::write(
            config.join("layouts/focus.json"),
            r#"{"name":"focus","root":{"type":"block","id":"ws","content":{"mod":"workspace"}}}"#,
        )
        .unwrap();

        seed_config_from_defaults(&shipped, &config).unwrap();

        assert!(
            fs::read_to_string(config.join("settings.json"))
                .unwrap()
                .contains("\"dark\"")
        );
        assert!(
            fs::read_to_string(config.join("keys.json"))
                .unwrap()
                .contains("\"mod+k\"")
        );
        assert!(
            fs::read_to_string(config.join("layouts/main.json"))
                .unwrap()
                .contains("\"conversation\"")
        );
        assert!(!config.join("layouts/focus.json").exists());

        let _ = fs::remove_dir_all(&shipped);
        let _ = fs::remove_dir_all(&config);
    }

    #[test]
    fn upgrades_unmodified_defaults_and_seeds_new_files_while_preserving_edits() {
        let shipped = temp_dir("ewe-shipped-sync");
        let config = temp_dir("ewe-config-sync");

        fs::create_dir_all(shipped.join("layouts")).unwrap();
        fs::create_dir_all(shipped.join("themes")).unwrap();
        fs::create_dir_all(shipped.join("app")).unwrap();
        fs::write(shipped.join("app").join("index.tsx"), "// fixed shell").unwrap();
        fs::write(shipped.join("settings.json"), r#"{"appearance":"light"}"#).unwrap();
        fs::write(shipped.join("keys.json"), r#"{"global":{"a":["x",{}]}}"#).unwrap();
        fs::write(shipped.join("layouts/main.json"), r#"{"name":"main","v":1}"#).unwrap();
        fs::write(shipped.join("themes/light.json"), r#"{"v":1}"#).unwrap();

        seed_config_from_defaults(&shipped, &config).unwrap();

        // 用户修改 settings.json，保留 layouts/main.json 与 themes/light.json 未修改
        fs::write(config.join("settings.json"), r#"{"appearance":"custom"}"#).unwrap();

        // 仓库更新 defaults 并新增一个主题文件
        fs::write(shipped.join("settings.json"), r#"{"appearance":"dark"}"#).unwrap();
        fs::write(shipped.join("layouts/main.json"), r#"{"name":"main","v":2}"#).unwrap();
        fs::write(shipped.join("themes/light.json"), r#"{"v":2}"#).unwrap();
        fs::write(shipped.join("themes/night.json"), r#"{"v":1}"#).unwrap();

        seed_config_from_defaults(&shipped, &config).unwrap();

        assert_eq!(
            fs::read_to_string(config.join("settings.json")).unwrap(),
            r#"{"appearance":"custom"}"#
        );
        assert_eq!(
            fs::read_to_string(config.join("layouts/main.json")).unwrap(),
            r#"{"name":"main","v":2}"#
        );
        assert_eq!(
            fs::read_to_string(config.join("themes/light.json")).unwrap(),
            r#"{"v":2}"#
        );
        assert_eq!(
            fs::read_to_string(config.join("themes/night.json")).unwrap(),
            r#"{"v":1}"#
        );

        let _ = fs::remove_dir_all(&shipped);
        let _ = fs::remove_dir_all(&config);
    }
}
