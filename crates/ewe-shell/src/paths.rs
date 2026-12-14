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

        let config_base = xdg_abs_dir(&get_env, "XDG_CONFIG_HOME")
            .unwrap_or_else(|| home.join(".config"));
        let data_base = xdg_abs_dir(&get_env, "XDG_DATA_HOME")
            .unwrap_or_else(|| home.join(".local").join("share"));
        let state_base = xdg_abs_dir(&get_env, "XDG_STATE_HOME")
            .unwrap_or_else(|| home.join(".local").join("state"));
        let cache_base = xdg_abs_dir(&get_env, "XDG_CACHE_HOME")
            .unwrap_or_else(|| home.join(".cache"));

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

/// 将只读的出厂默认配置目录（如 `./defaults`）中的基础配置种子复制到用户 XDG `config_dir`：
/// - 绝不修改 `shipped_dir`；
/// - 绝不覆盖用户已有的 `settings.json` / `keys.json` / `layouts/*.json` / `themes/*.json`。
pub fn seed_config_from_defaults(shipped_dir: &Path, config_dir: &Path) -> Result<()> {
    fs::create_dir_all(config_dir)?;

    if shipped_dir == config_dir || !shipped_dir.is_dir() {
        return Ok(());
    }

    for file in ["settings.json", "keys.json"] {
        let src = shipped_dir.join(file);
        let dst = config_dir.join(file);
        if src.is_file() && !dst.exists() {
            fs::copy(&src, &dst).with_context(|| {
                format!("初始化默认配置文件失败: {} -> {}", src.display(), dst.display())
            })?;
        }
    }

    for sub in ["layouts", "themes"] {
        let src_dir = shipped_dir.join(sub);
        let dst_dir = config_dir.join(sub);
        if !src_dir.is_dir() {
            continue;
        }
        fs::create_dir_all(&dst_dir)?;
        if has_json_files(&dst_dir)? {
            continue;
        }
        for entry in fs::read_dir(&src_dir)? {
            let path = entry?.path();
            if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Some(name) = path.file_name() {
                    let dst = dst_dir.join(name);
                    if !dst.exists() {
                        fs::copy(&path, &dst).with_context(|| {
                            format!("初始化默认目录失败: {} -> {}", path.display(), dst.display())
                        })?;
                    }
                }
            }
        }
    }

    Ok(())
}

fn has_json_files(dir: &Path) -> Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
            return Ok(true);
        }
    }
    Ok(false)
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
        fs::write(shipped.join("settings.json"), r#"{"appearance":"light"}"#).unwrap();
        fs::write(shipped.join("keys.json"), r#"{"global":{}}"#).unwrap();
        fs::write(shipped.join("layouts").join("main.json"), r#"{"name":"main"}"#).unwrap();
        fs::write(shipped.join("themes").join("light.json"), r##"{"background":"#fcfcfb"}"##).unwrap();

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

        let _ = fs::remove_dir_all(&shipped);
        let _ = fs::remove_dir_all(&config);
    }
}
