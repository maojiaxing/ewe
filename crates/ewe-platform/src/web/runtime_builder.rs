//! 原生跨平台 Web WASM 运行时构建与升级器（macOS / Windows / Linux 通用，无 shell 脚本依赖）：
//! - 直接通过 `cargo rustc -p ewe-platform --lib --target wasm32-unknown-unknown --release --crate-type cdylib`
//!   编译完整版 `nsh-platform-web`；
//! - 若系统未安装 `clang`，自动使用 `zig cc -target wasm32-freestanding` 与 `zig ar` 完成 `zstd-sys` 交叉编译；
//! - 使用纯 Rust `flate2` 将产物压缩为 `nsh.wasm.gz`，并从 Cargo registry 同步同版本 7 个官方浏览器 JS 文件；
//! - 生成 `manifest.json` 记录版本与体积信息，供 `ewe web build-runtime` / `ewe web upgrade-runtime` 原生调用。

use anyhow::{Context, Result, bail};
use flate2::{Compression, write::GzEncoder};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

pub const OFFICIAL_BROWSER_JS_FILES: &[&str] = &[
    "runtime.js",
    "bootstrap.js",
    "page.js",
    "realm.js",
    "loader.js",
    "web-bridge.js",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebRuntimeManifest {
    pub nsh_platform_web_version: String,
    pub wasm_bytes: u64,
    pub wasm_gz_bytes: u64,
    pub built_at_unix: u64,
}

#[derive(Debug, Clone)]
pub struct WebRuntimeBuildOptions {
    pub workspace_root: PathBuf,
    pub out_dir: PathBuf,
    pub release: bool,
}

struct TempShimDir(PathBuf);

impl Drop for TempShimDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn command_exists(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn ensure_wasm32_target_installed() -> Result<()> {
    let out = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .context("无法执行 rustup 检查已安装目标")?;
    if out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if stdout.lines().any(|l| l.trim() == "wasm32-unknown-unknown") {
            return Ok(());
        }
    }
    log::info!("[web-runtime] 正在安装 Rust target: wasm32-unknown-unknown ...");
    let status = Command::new("rustup")
        .args(["target", "add", "wasm32-unknown-unknown"])
        .status()
        .context("执行 `rustup target add wasm32-unknown-unknown` 失败")?;
    if !status.success() {
        bail!("安装 wasm32-unknown-unknown target 失败，请手动执行 `rustup target add wasm32-unknown-unknown`");
    }
    Ok(())
}

/// 当系统缺少 `clang` 但具备 `zig` 时，创建临时跨平台包装脚本将 `--target=wasm32-unknown-unknown` 映射到 `wasm32-freestanding`。
fn maybe_create_zig_wasm_shims() -> Result<Option<(TempShimDir, PathBuf, PathBuf)>> {
    if command_exists("clang") {
        return Ok(None);
    }
    if !command_exists("zig") {
        bail!(
            "编译 nsh-platform-web (zstd-sys) 到 wasm32 需要 `clang` 或 `zig`，当前环境均未找到"
        );
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ewe-zig-wasm-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir)?;

    #[cfg(windows)]
    let (cc_path, ar_path) = {
        let cc = dir.join("zig-wasm-cc.cmd");
        let ar = dir.join("zig-wasm-ar.cmd");
        fs::write(
            &cc,
            "@echo off\r\nsetlocal enabledelayedexpansion\r\nset ARGS=\r\n:loop\r\nif \"%~1\"==\"\" goto run\r\nif \"%~1\"==\"--target=wasm32-unknown-unknown\" (\r\n  set ARGS=!ARGS! -target wasm32-freestanding\r\n) else (\r\n  set ARGS=!ARGS! %1\r\n)\r\nshift\r\ngoto loop\r\n:run\r\nzig cc !ARGS!\r\n",
        )?;
        fs::write(&ar, "@echo off\r\nzig ar %*\r\n")?;
        (cc, ar)
    };

    #[cfg(not(windows))]
    let (cc_path, ar_path) = {
        use std::os::unix::fs::PermissionsExt;
        let cc = dir.join("zig-wasm-cc");
        let ar = dir.join("zig-wasm-ar");
        fs::write(
            &cc,
            "#!/usr/bin/env bash\nargs=()\nfor a in \"$@\"; do\n  case \"$a\" in\n    --target=wasm32-unknown-unknown) args+=(\"-target\" \"wasm32-freestanding\") ;;\n    *) args+=(\"$a\") ;;\n  esac\ndone\nexec zig cc \"${args[@]}\"\n",
        )?;
        fs::write(&ar, "#!/usr/bin/env bash\nexec zig ar \"$@\"\n")?;
        fs::set_permissions(&cc, fs::Permissions::from_mode(0o755))?;
        fs::set_permissions(&ar, fs::Permissions::from_mode(0o755))?;
        (cc, ar)
    };

    log::info!("[web-runtime] 未检测到 clang，已自动启用 zig cc / zig ar 进行 wasm32 编译");
    Ok(Some((TempShimDir(dir), cc_path, ar_path)))
}

/// 从 `Cargo.lock` 解析当前锁定的 `nsh-platform-web` 版本号。
pub fn parse_locked_nsh_platform_web_version(lock_content: &str) -> Option<String> {
    let mut in_pkg = false;
    for line in lock_content.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            in_pkg = false;
        } else if trimmed == r#"name = "nsh-platform-web""# {
            in_pkg = true;
        } else if in_pkg && let Some(rest) = trimmed.strip_prefix("version = ") {
            return Some(rest.trim_matches('"').to_string());
        }
    }
    None
}

fn find_cargo_registry_npw_dir(version_hint: Option<&str>) -> Option<PathBuf> {
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(".cargo"))
        })?;
    let registry_src = cargo_home.join("registry").join("src");
    let rd = fs::read_dir(&registry_src).ok()?;
    let mut candidates = Vec::new();
    for index_entry in rd.flatten() {
        let index_dir = index_entry.path();
        if !index_dir.is_dir() {
            continue;
        }
        if let Some(ver) = version_hint {
            let exact = index_dir.join(format!("nsh-platform-web-{ver}"));
            if exact.join("web").is_dir() {
                return Some(exact);
            }
        }
        if let Ok(sub) = fs::read_dir(&index_dir) {
            for entry in sub.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("nsh-platform-web-") && entry.path().join("web").is_dir() {
                    candidates.push(entry.path());
                }
            }
        }
    }
    candidates.sort();
    candidates.pop()
}

/// 编译完整版 `ewe-platform` (`wasm32-unknown-unknown`) 并同步官方浏览器 JS 到 `opts.out_dir`。
pub fn build_and_sync_web_runtime(opts: &WebRuntimeBuildOptions) -> Result<WebRuntimeManifest> {
    ensure_wasm32_target_installed()?;
    let _shims = maybe_create_zig_wasm_shims()?;

    let mut cmd = Command::new("cargo");
    cmd.current_dir(&opts.workspace_root);
    cmd.args([
        "rustc",
        "-p",
        "ewe-platform",
        "--lib",
        "--target",
        "wasm32-unknown-unknown",
        "--crate-type",
        "cdylib",
    ]);
    if opts.release {
        cmd.arg("--release");
        cmd.env("CARGO_PROFILE_RELEASE_OPT_LEVEL", "s");
        cmd.env("CARGO_PROFILE_RELEASE_LTO", "true");
        cmd.env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "1");
        cmd.env("CARGO_PROFILE_RELEASE_STRIP", "true");
    }
    if let Some((_, ref cc, ref ar)) = _shims {
        cmd.env("CC_wasm32_unknown_unknown", cc);
        cmd.env("AR_wasm32_unknown_unknown", ar);
    }

    log::info!(
        "[web-runtime] 开始编译 ewe-platform (wasm32-unknown-unknown, release={})...",
        opts.release
    );
    let status = cmd
        .status()
        .context("执行 cargo rustc 编译 wasm32 运行时失败")?;
    if !status.success() {
        bail!("编译 ewe-platform wasm32 运行时失败（退出码 {:?}）", status.code());
    }

    let profile_dir = if opts.release { "release" } else { "debug" };
    let wasm_src = opts
        .workspace_root
        .join("target")
        .join("wasm32-unknown-unknown")
        .join(profile_dir)
        .join("ewe_platform.wasm");
    let raw_wasm = fs::read(&wasm_src)
        .with_context(|| format!("读取编译产物失败: {}", wasm_src.display()))?;
    let wasm_bytes = raw_wasm.len() as u64;

    fs::create_dir_all(opts.out_dir.join("browser"))?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&raw_wasm)?;
    let gz_bytes = encoder.finish()?;
    let wasm_gz_bytes = gz_bytes.len() as u64;

    let gz_dst = opts.out_dir.join("nsh.wasm.gz");
    fs::write(&gz_dst, &gz_bytes)
        .with_context(|| format!("写入 {} 失败", gz_dst.display()))?;
    let _ = fs::remove_file(opts.out_dir.join("nsh.wasm"));

    let locked_ver = fs::read_to_string(opts.workspace_root.join("Cargo.lock"))
        .ok()
        .and_then(|s| parse_locked_nsh_platform_web_version(&s));
    let npw_dir = find_cargo_registry_npw_dir(locked_ver.as_deref())
        .context("未在 Cargo registry 中找到 nsh-platform-web 源码目录，无法同步官方 JS 运行时")?;
    let web_src = npw_dir.join("web");
    fs::copy(web_src.join("nsh.js"), opts.out_dir.join("nsh.js"))?;
    for file in OFFICIAL_BROWSER_JS_FILES {
        fs::copy(
            web_src.join("browser").join(file),
            opts.out_dir.join("browser").join(file),
        )?;
    }

    let version = locked_ver.unwrap_or_else(|| {
        npw_dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s| s.strip_prefix("nsh-platform-web-"))
            .unwrap_or("unknown")
            .to_string()
    });

    let manifest = WebRuntimeManifest {
        nsh_platform_web_version: version,
        wasm_bytes,
        wasm_gz_bytes,
        built_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    };
    fs::write(
        opts.out_dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;

    log::info!(
        "[web-runtime] 已生成 Web 运行时 -> {} (nsh-platform-web v{}, raw={:.2} MB, gz={:.2} MB)",
        opts.out_dir.display(),
        manifest.nsh_platform_web_version,
        wasm_bytes as f64 / (1024.0 * 1024.0),
        wasm_gz_bytes as f64 / (1024.0 * 1024.0)
    );
    Ok(manifest)
}

/// 探测工作区根目录（含 `crates/ewe-platform/Cargo.toml`）。
pub fn detect_workspace_root(start: &Path) -> Option<PathBuf> {
    let mut cur = start.to_path_buf();
    loop {
        if cur.join("crates/ewe-platform/Cargo.toml").is_file() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// 读取指定目录中的 `manifest.json`（若存在）。
pub fn read_manifest(dir: &Path) -> Option<WebRuntimeManifest> {
    let raw = fs::read_to_string(dir.join("manifest.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

/// 检查指定目录是否具备完整的官方 Web 运行时资产（`nsh.wasm.gz`/`nsh.wasm` + 7 个 JS）。
pub fn is_runtime_dir_complete(dir: &Path) -> bool {
    let has_wasm = dir.join("nsh.wasm.gz").is_file() || dir.join("nsh.wasm").is_file();
    let has_entry = dir.join("nsh.js").is_file();
    let has_browser = OFFICIAL_BROWSER_JS_FILES
        .iter()
        .all(|f| dir.join("browser").join(f).is_file());
    has_wasm && has_entry && has_browser
}

static RUNTIME_BUILDING: AtomicBool = AtomicBool::new(false);
static LAST_BUILD_ERROR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

pub fn is_runtime_building() -> bool {
    RUNTIME_BUILDING.load(Ordering::Acquire)
}

pub fn last_build_error() -> Option<String> {
    LAST_BUILD_ERROR
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .clone()
}

/// 判断是否需要自动构建/升级 Web WASM 运行时：
/// - 若已存在可用运行时且（在源码工作区内）`manifest.json` 版本与 `Cargo.lock` 一致，则返回 `false`；
/// - 否则若当前可定位到源码工作区，在后台自动触发构建并同步到 `cache_dir/nsh-web/`，完成后通过 `ready_tx` 广播通知浏览器自动刷新。
pub fn ensure_web_runtime_auto(
    search_dirs: &[PathBuf],
    cache_dir: &Path,
    ready_tx: broadcast::Sender<()>,
) -> bool {
    #[cfg(feature = "embed-web-wasm")]
    {
        let _ = (search_dirs, cache_dir, ready_tx);
        return true;
    }

    #[cfg(not(feature = "embed-web-wasm"))]
    {
        let cwd = std::env::current_dir().ok();
        let workspace_root = cwd.as_deref().and_then(detect_workspace_root);
        let locked_ver = workspace_root
            .as_ref()
            .and_then(|root| fs::read_to_string(root.join("Cargo.lock")).ok())
            .and_then(|s| parse_locked_nsh_platform_web_version(&s));

        // 检查现有查找目录是否已有完整且版本一致的运行时
        for dir in search_dirs {
            if !is_runtime_dir_complete(dir) {
                continue;
            }
            if let (Some(expected), Some(manifest)) = (locked_ver.as_deref(), read_manifest(dir)) {
                if manifest.nsh_platform_web_version != expected {
                    log::info!(
                        "[web-runtime] 检测到 nsh-platform-web 版本变更 ({} -> {})，将自动重建缓存",
                        manifest.nsh_platform_web_version,
                        expected
                    );
                    continue;
                }
            }
            return true;
        }

        // 未命中完整缓存：若在源码工作区内且尚未有构建任务运行，则自动后台构建
        let Some(workspace_root) = workspace_root else {
            log::warn!(
                "[web-runtime] 未找到已构建的 nsh-platform-web 运行时（nsh.wasm.gz / nsh.js），且当前不在源码工作区"
            );
            return false;
        };

        if RUNTIME_BUILDING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        *LAST_BUILD_ERROR
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap() = None;

        let out_dir = cache_dir.join("nsh-web");
        log::info!(
            "[web-runtime] 未检测到就绪的 Web WASM 运行时，已自动启动后台构建 -> {}",
            out_dir.display()
        );

        let opts = WebRuntimeBuildOptions {
            workspace_root,
            out_dir,
            release: true,
        };
        tokio::task::spawn_blocking(move || {
            let res = build_and_sync_web_runtime(&opts);
            match res {
                Ok(_) => {
                    *LAST_BUILD_ERROR
                        .get_or_init(|| Mutex::new(None))
                        .lock()
                        .unwrap() = None;
                    RUNTIME_BUILDING.store(false, Ordering::Release);
                    let _ = ready_tx.send(());
                }
                Err(err) => {
                    log::error!("[web-runtime] 自动构建 Web WASM 运行时失败: {err:#}");
                    *LAST_BUILD_ERROR
                        .get_or_init(|| Mutex::new(None))
                        .lock()
                        .unwrap() = Some(err.to_string());
                    RUNTIME_BUILDING.store(false, Ordering::Release);
                }
            }
        });
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nsh_platform_web_version_from_cargo_lock() {
        let sample = r#"
[[package]]
name = "nsh-core"
version = "0.9.0"

[[package]]
name = "nsh-platform-web"
version = "0.9.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
        assert_eq!(
            parse_locked_nsh_platform_web_version(sample).as_deref(),
            Some("0.9.0")
        );
    }
}
