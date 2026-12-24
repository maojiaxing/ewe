//! 原生跨平台 Web WASM 运行时构建与升级器（macOS / Windows / Linux 通用，无 shell 脚本依赖）：
//! - 直接通过 `cargo rustc -p ewe-platform --lib --target wasm32-unknown-unknown --release --crate-type cdylib`
//!   编译完整版 `nsh-platform-web`；
//! - 实际探测 `clang` 是否支持 `wasm32-unknown-unknown`（规避 macOS 系统 Apple Clang 无 wasm32 后端问题），
//!   按序回退到 Homebrew LLVM `clang`/`llvm-ar` 或 `zig cc -target wasm32-freestanding` + `zig ar`；
//! - 使用纯 Rust `flate2` 将产物压缩为 `nsh.wasm.gz`，并从 Cargo registry 同步同版本 7 个官方浏览器 JS 文件；
//! - 生成 `manifest.json` 记录版本与体积信息，供 `ewe web build-runtime` / `ewe web upgrade-runtime` 原生调用。

use anyhow::{Context, Result, bail};
use ewe_core::copy_store::write_atomic;
use flate2::{Compression, write::GzEncoder};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
        .arg(if bin == "zig" { "version" } else { "--version" })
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
        bail!(
            "安装 wasm32-unknown-unknown target 失败，请手动执行 `rustup target add wasm32-unknown-unknown`"
        );
    }
    Ok(())
}

#[derive(Default)]
struct WasmCToolchain {
    _temp_dir: Option<TempShimDir>,
    cc: Option<PathBuf>,
    ar: Option<PathBuf>,
}

/// 实际探测指定 `clang` 是否具备 `wasm32-unknown-unknown` 后端目标。
/// macOS 系统自带 Apple Clang 虽存在于 `/usr/bin/clang`，但不包含 wasm32 target，
/// 若仅判断 `clang --version` 会导致编译 `zstd-sys` 时报 `No available targets are compatible with triple "wasm32-unknown-unknown"`。
fn clang_supports_wasm32(clang_bin: &Path) -> bool {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let probe_obj =
        std::env::temp_dir().join(format!("ewe-wasm-probe-{}-{nanos}.o", std::process::id()));
    let Ok(mut child) = Command::new(clang_bin)
        .args([
            "--target=wasm32-unknown-unknown",
            "-x",
            "c",
            "-c",
            "-",
            "-o",
        ])
        .arg(&probe_obj)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"int _ewe_wasm_probe(void) { return 0; }\n");
    }
    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
    let _ = fs::remove_file(&probe_obj);
    ok
}

fn llvm_clang_candidates() -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut out = Vec::new();
    #[cfg(target_os = "macos")]
    {
        out.push(PathBuf::from("/opt/homebrew/opt/llvm/bin/clang"));
        out.push(PathBuf::from("/usr/local/opt/llvm/bin/clang"));
    }
    #[cfg(windows)]
    {
        let pf = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        let pf86 = std::env::var_os("ProgramFiles(x86)")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
        out.push(pf.join(r"LLVM\bin\clang.exe"));
        out.push(pf86.join(r"LLVM\bin\clang.exe"));
        for root in [&pf, &pf86] {
            for year in ["2022", "2019"] {
                for edition in ["BuildTools", "Community", "Professional", "Enterprise"] {
                    let llvm = root
                        .join("Microsoft Visual Studio")
                        .join(year)
                        .join(edition)
                        .join(r"VC\Tools\Llvm");
                    out.push(llvm.join(r"x64\bin\clang.exe"));
                    out.push(llvm.join(r"bin\clang.exe"));
                }
            }
        }
        if let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            out.push(profile.join(r"scoop\apps\llvm\current\bin\clang.exe"));
            out.push(profile.join(r"scoop\shims\clang.exe"));
        }
        for env_dir in ["ucrt64", "clang64", "mingw64"] {
            out.push(
                PathBuf::from(r"C:\msys64")
                    .join(env_dir)
                    .join(r"bin\clang.exe"),
            );
        }
    }
    out
}

fn find_llvm_clang() -> Option<(PathBuf, Option<PathBuf>)> {
    let ar_name = format!("llvm-ar{}", std::env::consts::EXE_SUFFIX);
    for cc in llvm_clang_candidates() {
        if cc.is_file() && clang_supports_wasm32(&cc) {
            let sibling_ar = cc.with_file_name(&ar_name);
            let ar = if sibling_ar.is_file() {
                Some(sibling_ar)
            } else if command_exists("llvm-ar") {
                Some(PathBuf::from("llvm-ar"))
            } else {
                None
            };
            return Some((cc, ar));
        }
    }
    None
}

fn find_zig_bin() -> Option<PathBuf> {
    if command_exists("zig") {
        return Some(PathBuf::from("zig"));
    }
    #[cfg(windows)]
    {
        let mut candidates = Vec::new();
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            candidates.push(local.join(r"Microsoft\WinGet\Links\zig.exe"));
        }
        if let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            candidates.push(profile.join(r"scoop\shims\zig.exe"));
        }
        for zig in candidates {
            if zig.is_file() {
                return Some(zig);
            }
        }
    }
    None
}

#[cfg(windows)]
fn render_windows_zig_cc_shim(zig_bin: &Path) -> String {
    let zig = zig_bin.display();
    // Use `%*` string replacement instead of `%1` shifting because `cmd.exe` splits `=` into
    // separate tokens, which would mangle `--target=wasm32-unknown-unknown` and `-DFOO=1`.
    format!(
        "@echo off\r\n\
         setlocal\r\n\
         set \"ARGS=%*\"\r\n\
         set \"ARGS=%ARGS:--target=wasm32-unknown-unknown=-target wasm32-freestanding%\"\r\n\
         set \"ARGS=%ARGS:--target wasm32-unknown-unknown=-target wasm32-freestanding%\"\r\n\
         set \"ARGS=%ARGS:-target wasm32-unknown-unknown=-target wasm32-freestanding%\"\r\n\
         \"{zig}\" cc -fno-sanitize=all %ARGS%\r\n"
    )
}

// Zig debug C 默认依赖 UBSan；freestanding wasm 没有相应运行库。
fn create_zig_wasm_shims(zig_bin: &Path) -> Result<WasmCToolchain> {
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
        fs::write(&cc, render_windows_zig_cc_shim(zig_bin))?;
        fs::write(
            &ar,
            format!("@echo off\r\n\"{}\" ar %*\r\n", zig_bin.display()),
        )?;
        (cc, ar)
    };

    #[cfg(not(windows))]
    let (cc_path, ar_path) = {
        use std::os::unix::fs::PermissionsExt;
        let _ = zig_bin;
        let cc = dir.join("zig-wasm-cc");
        let ar = dir.join("zig-wasm-ar");
        fs::write(
            &cc,
            "#!/usr/bin/env bash\nargs=()\nprev_target=0\nfor a in \"$@\"; do\n  if [ \"$prev_target\" = \"1\" ]; then\n    prev_target=0\n    case \"$a\" in\n      wasm32-unknown-unknown) args+=(\"wasm32-freestanding\") ;;\n      *) args+=(\"$a\") ;;\n    esac\n  else\n    case \"$a\" in\n      --target=wasm32-unknown-unknown) args+=(\"-target\" \"wasm32-freestanding\") ;;\n      -target|--target) prev_target=1; args+=(\"-target\") ;;\n      *) args+=(\"$a\") ;;\n    esac\n  fi\ndone\nexec zig cc -fno-sanitize=all \"${args[@]}\"\n",
        )?;
        fs::write(&ar, "#!/usr/bin/env bash\nexec zig ar \"$@\"\n")?;
        fs::set_permissions(&cc, fs::Permissions::from_mode(0o755))?;
        fs::set_permissions(&ar, fs::Permissions::from_mode(0o755))?;
        (cc, ar)
    };

    Ok(WasmCToolchain {
        _temp_dir: Some(TempShimDir(dir)),
        cc: Some(cc_path),
        ar: Some(ar_path),
    })
}

/// 解析可用的 `wasm32-unknown-unknown` C 工具链：
/// 1. 若用户显式设置了 `CC_wasm32_unknown_unknown`，尊重用户配置；
/// 2. 探测 `PATH` 中的 `clang` 是否真正支持 `--target=wasm32-unknown-unknown`；
/// 3. 若未找到或不支持，自动查找常见安装路径下的 LLVM `clang`/`llvm-ar`（Windows LLVM / VS / Scoop / MSYS2、macOS Homebrew）；
/// 4. 若仍不可用，自动回退到 `zig cc -target wasm32-freestanding` 与 `zig ar`。
fn resolve_wasm32_c_toolchain() -> Result<WasmCToolchain> {
    if std::env::var_os("CC_wasm32_unknown_unknown").is_some_and(|v| !v.is_empty()) {
        return Ok(WasmCToolchain::default());
    }

    let ar_already_set =
        std::env::var_os("AR_wasm32_unknown_unknown").is_some_and(|v| !v.is_empty());

    if clang_supports_wasm32(Path::new("clang")) {
        let ar = if !ar_already_set && command_exists("llvm-ar") {
            Some(PathBuf::from("llvm-ar"))
        } else {
            None
        };
        return Ok(WasmCToolchain {
            _temp_dir: None,
            cc: None,
            ar,
        });
    }

    if let Some((cc, ar)) = find_llvm_clang() {
        let ar = if ar_already_set { None } else { ar };
        log::info!(
            "[web-runtime] 已自动使用 LLVM clang: {} (ar={:?})",
            cc.display(),
            ar
        );
        return Ok(WasmCToolchain {
            _temp_dir: None,
            cc: Some(cc),
            ar,
        });
    }

    if let Some(zig_bin) = find_zig_bin() {
        let mut shims = create_zig_wasm_shims(&zig_bin)?;
        if ar_already_set {
            shims.ar = None;
        }
        log::info!(
            "[web-runtime] 未检测到支持 wasm32-unknown-unknown 的 clang，已自动启用 {} cc / ar 进行 wasm32 编译",
            zig_bin.display()
        );
        return Ok(shims);
    }

    #[cfg(windows)]
    let install_hint = "Windows: `winget install LLVM.LLVM` 或 `winget install zig.zig`（也可在 Visual Studio Installer 中勾选 \"C++ Clang tools for Windows\"）";
    #[cfg(target_os = "macos")]
    let install_hint =
        "macOS: `brew install llvm` 或 `brew install zig`（系统自带 Apple Clang 不含 wasm32 后端）";
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let install_hint =
        "Linux: 安装 `clang` / `llvm`（如 `sudo apt install clang llvm`）或安装 `zig`";

    bail!(
        "编译 nsh-platform-web (zstd-sys) 到 wasm32-unknown-unknown 需要支持 wasm32 目标的 `clang` 或 `zig`。\n\
         请安装 LLVM 或 Zig（{install_hint}），或通过 CC_wasm32_unknown_unknown / AR_wasm32_unknown_unknown 指定工具链后重试。"
    );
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
    let _toolchain = resolve_wasm32_c_toolchain()?;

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
    if let Some(ref cc) = _toolchain.cc {
        cmd.env("CC_wasm32_unknown_unknown", cc);
    }
    if let Some(ref ar) = _toolchain.ar {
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
        bail!(
            "编译 ewe-platform wasm32 运行时失败（退出码 {:?}）",
            status.code()
        );
    }

    let profile_dir = if opts.release { "release" } else { "debug" };
    let wasm_src = opts
        .workspace_root
        .join("target")
        .join("wasm32-unknown-unknown")
        .join(profile_dir)
        .join("ewe_platform.wasm");
    let raw_wasm =
        fs::read(&wasm_src).with_context(|| format!("读取编译产物失败: {}", wasm_src.display()))?;
    let wasm_bytes = raw_wasm.len() as u64;

    fs::create_dir_all(opts.out_dir.join("browser"))?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&raw_wasm)?;
    let gz_bytes = encoder.finish()?;
    let wasm_gz_bytes = gz_bytes.len() as u64;

    let gz_dst = opts.out_dir.join("nsh.wasm.gz");
    write_atomic(&gz_dst, &gz_bytes)
        .with_context(|| format!("原子写入 {} 失败", gz_dst.display()))?;
    let _ = fs::remove_file(opts.out_dir.join("nsh.wasm"));

    let locked_ver = fs::read_to_string(opts.workspace_root.join("Cargo.lock"))
        .ok()
        .and_then(|s| parse_locked_nsh_platform_web_version(&s));
    let npw_dir = find_cargo_registry_npw_dir(locked_ver.as_deref())
        .context("未在 Cargo registry 中找到 nsh-platform-web 源码目录，无法同步官方 JS 运行时")?;
    let web_src = npw_dir.join("web");
    copy_file_atomic(&web_src.join("nsh.js"), &opts.out_dir.join("nsh.js"))?;
    for file in OFFICIAL_BROWSER_JS_FILES {
        copy_file_atomic(
            &web_src.join("browser").join(file),
            &opts.out_dir.join("browser").join(file),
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
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    write_atomic(&opts.out_dir.join("manifest.json"), &manifest_bytes)?;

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

fn copy_file_atomic(src: &Path, dst: &Path) -> Result<()> {
    let bytes = fs::read(src).with_context(|| format!("读取 {} 失败", src.display()))?;
    write_atomic(dst, &bytes).with_context(|| format!("原子写入 {} 失败", dst.display()))
}

static RUNTIME_BUILDING: AtomicBool = AtomicBool::new(false);
static LAST_BUILD_ERROR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

/// RAII 守卫：确保无论构建正常返回、报错还是发生 panic，`RUNTIME_BUILDING` 标志都会复位。
struct RuntimeBuildingGuard<'a>(&'a AtomicBool);

impl<'a> RuntimeBuildingGuard<'a> {
    fn try_acquire(flag: &'a AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(flag))
    }
}

impl Drop for RuntimeBuildingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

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

/// 解析 Web 运行时默认安装目录：优先使用当前可执行文件同级 `nsh/` 目录；
/// 若无法解析可执行文件路径，则回退到 `cache_dir/nsh-web/`。
pub fn default_web_runtime_dir(cache_dir: &Path) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("nsh")))
        .unwrap_or_else(|| cache_dir.join("nsh-web"))
}

/// 选取自动构建 Web 运行时的输出目录：优先写入可执行文件同级 `nsh/`（若目录可写）；
/// 若安装目录只读（如系统受保护目录），再回退到 `cache_dir/nsh-web/`。
fn writable_web_runtime_dir(cache_dir: &Path) -> PathBuf {
    if let Some(install_dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("nsh")))
    {
        if fs::create_dir_all(&install_dir).is_ok() {
            let probe = install_dir.join(format!(".ewe-write-probe-{}", std::process::id()));
            if fs::write(&probe, b"").is_ok() {
                let _ = fs::remove_file(&probe);
                return install_dir;
            }
        }
    }
    cache_dir.join("nsh-web")
}

/// 判断是否需要自动构建/升级 Web WASM 运行时：
/// - 若已存在可用运行时且（在源码工作区内）`manifest.json` 版本与 `Cargo.lock` 一致，则返回 `true`；
/// - 否则若当前可定位到源码工作区，在后台自动触发构建并优先同步到可执行文件同级 `nsh/`（安装目录不可写时回退到 `cache_dir/nsh-web/`），完成后通过 `ready_tx` 广播通知浏览器自动刷新。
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

        let Some(build_guard) = RuntimeBuildingGuard::try_acquire(&RUNTIME_BUILDING) else {
            return false;
        };
        *LAST_BUILD_ERROR
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap() = None;

        let out_dir = writable_web_runtime_dir(cache_dir);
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
            let guard = build_guard;
            let res = build_and_sync_web_runtime(&opts);
            match res {
                Ok(_) => {
                    *LAST_BUILD_ERROR
                        .get_or_init(|| Mutex::new(None))
                        .lock()
                        .unwrap() = None;
                    drop(guard);
                    let _ = ready_tx.send(());
                }
                Err(err) => {
                    log::error!("[web-runtime] 自动构建 Web WASM 运行时失败: {err:#}");
                    *LAST_BUILD_ERROR
                        .get_or_init(|| Mutex::new(None))
                        .lock()
                        .unwrap() = Some(err.to_string());
                    drop(guard);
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

    #[cfg(unix)]
    #[test]
    fn clang_probe_rejects_compiler_without_wasm32_target() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ewe-fake-apple-clang-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let fake_clang = dir.join("clang");
        fs::write(
            &fake_clang,
            "#!/usr/bin/env bash\necho \"error: unable to create target: 'No available targets are compatible with triple \\\"wasm32-unknown-unknown\\\"'\" >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&fake_clang, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(!clang_supports_wasm32(&fake_clang));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn zig_wasm_shims_compile_and_archive_wasm32_object() {
        if !command_exists("zig") {
            return;
        }
        let toolchain = create_zig_wasm_shims(Path::new("zig")).unwrap();
        let cc = toolchain.cc.as_ref().unwrap();
        let ar = toolchain.ar.as_ref().unwrap();

        let dir = std::env::temp_dir().join(format!("ewe-zig-shim-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let c_file = dir.join("sample.c");
        let o_file = dir.join("sample.o");
        let a_file = dir.join("libsample.a");
        fs::write(&c_file, "int add(int a, int b) { return a + b; }\n").unwrap();

        let cc_status = Command::new(cc)
            .args([
                "-Os",
                "-ffunction-sections",
                "-fdata-sections",
                "--target=wasm32-unknown-unknown",
                "-c",
            ])
            .arg(&c_file)
            .arg("-o")
            .arg(&o_file)
            .status()
            .unwrap();
        assert!(
            cc_status.success(),
            "zig-wasm-cc 应成功编译 wasm32 目标文件"
        );
        assert!(o_file.is_file());

        let ar_status = Command::new(ar)
            .arg("crs")
            .arg(&a_file)
            .arg(&o_file)
            .status()
            .unwrap();
        assert!(ar_status.success(), "zig-wasm-ar 应成功打包静态库");
        assert!(a_file.is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_web_runtime_dir_prefers_exe_sibling_nsh() {
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let fallback_cache = std::env::temp_dir().join("ewe-fallback-cache-unused");
        assert_eq!(
            default_web_runtime_dir(&fallback_cache),
            exe_dir.join("nsh")
        );
    }

    #[test]
    fn runtime_building_guard_resets_flag_on_panic_and_copy_file_atomic_leaves_no_temps() {
        let flag = AtomicBool::new(false);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = RuntimeBuildingGuard::try_acquire(&flag).expect("first acquire succeeds");
            assert!(flag.load(Ordering::Acquire));
            assert!(
                RuntimeBuildingGuard::try_acquire(&flag).is_none(),
                "concurrent acquire must be rejected while active"
            );
            panic!("simulated runtime build panic");
        }));
        assert!(panicked.is_err());
        assert!(
            !flag.load(Ordering::Acquire),
            "RUNTIME_BUILDING guard must reset flag on panic"
        );
        assert!(
            RuntimeBuildingGuard::try_acquire(&flag).is_some(),
            "flag must be re-acquirable after panic recovery"
        );

        let dir = std::env::temp_dir().join(format!(
            "ewe-runtime-atomic-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.js");
        let dst = dir.join("nsh.js");
        fs::write(&dst, b"old-content").unwrap();
        fs::write(&src, b"new-runtime-js").unwrap();
        copy_file_atomic(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"new-runtime-js");
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries.len(), 2, "no temp files should remain: {entries:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
