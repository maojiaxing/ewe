#![allow(dead_code)]
// A1 基建模块，A2–A4 将逐步接入完整无头预览、裁剪截图与浏览器验收调用
//! A1：Rust 轻量 CDP（Chrome DevTools Protocol）客户端。
//!
//! 安全与资源边界（见 docs/designs/devtools_design.md §7.4）：
//! - 复用工作区 `tokio-tungstenite`，不引入 Node.js / Playwright，不开启 `nsh-platform-*/dev`；
//! - 仅封装受限 CDP 原语（`Target`、`Emulation`、`Page.navigate`、`Page.captureScreenshot`、`Fetch`、`Runtime`/`Log` 异常捕获），
//!   严禁向调用方暴露任意 JS 执行（无 `Runtime.evaluate` 入口）；
//! - 浏览器懒启动、独立 OS 进程组 + 独立 `BrowserContext` + 0700 临时 profile 目录；
//! - 超时、断连、策略禁调试或宿主关闭时立即回收整个进程组并删除临时目录。

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use ulid::Ulid;

const MAX_STDERR_BYTES: usize = 4096;
const MAX_DIAGNOSTICS: usize = 128;
const MAX_CLIP_EDGE: f64 = 4096.0;
const MAX_CLIP_PIXELS: f64 = 4_000_000.0;
const MAX_SCREENSHOT_BYTES: usize = 8 * 1024 * 1024;
const DRIVER_OUTBOUND_CAP: usize = 128;

/// CDP 各阶段的有界超时配置。
#[derive(Clone, Copy, Debug)]
pub struct CdpTimeouts {
    pub launch: Duration,
    pub connect: Duration,
    pub command: Duration,
    pub navigate: Duration,
    pub screenshot: Duration,
    pub close: Duration,
}

impl Default for CdpTimeouts {
    fn default() -> Self {
        Self {
            // Windows Edge 冷启动新 profile 与首个 Renderer 进程实测可达 ~9-10s，
            // 留足 15s 启动预算同时保持常规 CDP 命令 5s 紧约束。
            launch: Duration::from_secs(15),
            connect: Duration::from_secs(5),
            command: Duration::from_secs(5),
            navigate: Duration::from_secs(10),
            screenshot: Duration::from_secs(5),
            close: Duration::from_secs(3),
        }
    }
}

/// CDP 客户端错误（与 DevTools 稳定错误分类对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdpError {
    BrowserNotFound,
    DebuggingDisabled(String),
    LaunchFailed(String),
    Timeout(&'static str),
    Protocol(String),
    UrlBlocked(String),
    InvalidClip(String),
    ImageTooLarge(usize),
}

impl CdpError {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::BrowserNotFound | Self::DebuggingDisabled(_) => "unsupported",
            Self::Timeout(_) => "timeout",
            Self::UrlBlocked(_) | Self::InvalidClip(_) | Self::ImageTooLarge(_) => "invalid_params",
            Self::LaunchFailed(_) | Self::Protocol(_) => "target_unavailable",
        }
    }
}

impl fmt::Display for CdpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BrowserNotFound => write!(f, "no compatible Chromium/Chrome/Edge browser found"),
            Self::DebuggingDisabled(msg) => {
                write!(f, "browser remote debugging disabled by policy: {msg}")
            }
            Self::LaunchFailed(msg) => write!(f, "failed to launch headless browser: {msg}"),
            Self::Timeout(phase) => write!(f, "cdp operation timed out during {phase}"),
            Self::Protocol(msg) => write!(f, "cdp protocol error: {msg}"),
            Self::UrlBlocked(url) => write!(f, "url blocked by fetch policy: {url}"),
            Self::InvalidClip(msg) => write!(f, "invalid screenshot clip: {msg}"),
            Self::ImageTooLarge(bytes) => write!(f, "screenshot exceeds byte limit: {bytes}"),
        }
    }
}

impl std::error::Error for CdpError {}

/// 视口尺寸配置（用于 `Emulation.setDeviceMetricsOverride`）。
#[derive(Clone, Copy, Debug)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub device_scale_factor: f64,
}

impl Viewport {
    pub(crate) fn validate(self) -> Result<Self, CdpError> {
        if self.width == 0
            || self.height == 0
            || self.width as f64 > MAX_CLIP_EDGE
            || self.height as f64 > MAX_CLIP_EDGE
            || !self.device_scale_factor.is_finite()
            || !(0.5..=3.0).contains(&self.device_scale_factor)
        {
            return Err(CdpError::InvalidClip(
                "viewport dimensions or scale out of bounds".into(),
            ));
        }
        Ok(self)
    }
}

/// 裁剪截图参数（受最大边长与像素预算约束）。
#[derive(Clone, Copy, Debug)]
pub struct ScreenshotClip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
}

impl ScreenshotClip {
    pub(crate) fn validate(self) -> Result<Self, CdpError> {
        let all_finite = [self.x, self.y, self.width, self.height, self.scale]
            .iter()
            .all(|v| v.is_finite());
        if !all_finite
            || self.x < 0.0
            || self.y < 0.0
            || self.width < 1.0
            || self.height < 1.0
            || self.width > MAX_CLIP_EDGE
            || self.height > MAX_CLIP_EDGE
            || !(0.5..=3.0).contains(&self.scale)
        {
            return Err(CdpError::InvalidClip(
                "clip coordinates, dimensions, or scale out of bounds".into(),
            ));
        }
        let pixels = (self.width * self.scale) * (self.height * self.scale);
        if pixels > MAX_CLIP_PIXELS {
            return Err(CdpError::InvalidClip(format!(
                "clip pixel budget exceeded ({pixels:.0} > {MAX_CLIP_PIXELS:.0})"
            )));
        }
        Ok(self)
    }
}

/// 已解码并校验过 PNG 头部的裁剪截图。
#[derive(Clone, Debug)]
pub struct Screenshot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// 会话期间捕获的受限诊断（`Runtime` / `Log` 异常与被拦截网络请求）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserDiagnostic {
    pub source: &'static str,
    pub level: &'static str,
    pub message: String,
    pub url: Option<String>,
    pub line: Option<u64>,
    pub column: Option<u64>,
}

/// 经由只读 CDP `DOM` / `CSS` 域直接读取的独立浏览器节点观测（不执行任何页面 JS）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomNodeObservation {
    pub match_count: usize,
    pub text: Option<String>,
    pub visible: bool,
}

/// 严格的网络放行白名单：仅放行 `http://127.0.0.1:<port>` 下指定路径前缀，
/// 永远拒绝外网、其他端口与路径穿越；按模式限制 `/api/*`、`/ws` 或 `/__dev/*`。
#[derive(Clone, Debug)]
pub struct FetchPolicy {
    allowed_port: u16,
    allowed_path_prefixes: Vec<String>,
    allow_business_routes: bool,
    deny_dev_routes: bool,
}

impl FetchPolicy {
    /// 放行当前端口上的所有本机路径（含 `/api/*` 与 `/ws`，仅用于真实 Web 工作台浏览器回归测试，绝不用于候选预览）。
    pub fn loopback_full_app_for_test(port: u16) -> Self {
        Self {
            allowed_port: port,
            allowed_path_prefixes: vec!["/".into()],
            allow_business_routes: true,
            deny_dev_routes: false,
        }
    }

    /// 仅用于 `--dev-defaults` 模式的主工作台无头自检：
    /// 仅放行本机 loopback 主应用、`/app-frame.html`、`/api/*`、`/nsh/*` 与 `/favicon.ico`，
    /// 显式阻断所有 `/__dev/*`（审批栏、配对、启用、信任与预览接口）以及一切外网/跨端口请求。
    pub fn dev_defaults_workbench(port: u16) -> Self {
        Self {
            allowed_port: port,
            allowed_path_prefixes: vec![
                "/".into(),
                "/app-frame.html".into(),
                "/api/".into(),
                "/nsh/".into(),
                "/favicon.ico".into(),
            ],
            allow_business_routes: true,
            deny_dev_routes: true,
        }
    }

    pub fn loopback(port: u16, allowed_path_prefixes: Vec<String>) -> Self {
        Self {
            allowed_port: port,
            allowed_path_prefixes,
            allow_business_routes: false,
            deny_dev_routes: false,
        }
    }

    pub(crate) fn is_allowed(&self, url: &str) -> bool {
        if self.allowed_port == 0 || self.allowed_path_prefixes.is_empty() {
            return false;
        }
        let prefix = format!("http://127.0.0.1:{}", self.allowed_port);
        let Some(rest) = url.strip_prefix(&prefix) else {
            return false;
        };
        if !rest.starts_with('/') {
            return false;
        }
        let path = rest.split(['?', '#']).next().unwrap_or("");
        if path.is_empty() || path.contains('\0') || path.contains('\\') || path.contains("..") {
            return false;
        }
        let lower = path.to_ascii_lowercase();
        if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
            return false;
        }
        if self.deny_dev_routes && (path == "/__dev" || path.starts_with("/__dev/")) {
            return false;
        }
        if !self.allow_business_routes
            && (path == "/api"
                || path.starts_with("/api/")
                || path == "/ws"
                || path.starts_with("/ws/"))
        {
            return false;
        }
        self.allowed_path_prefixes.iter().any(|allowed| {
            if allowed == "/" {
                if self.deny_dev_routes {
                    path == "/"
                } else {
                    path.starts_with('/')
                }
            } else if allowed.ends_with('/') {
                path.starts_with(allowed.as_str())
            } else {
                path == allowed || path.starts_with(&format!("{allowed}/"))
            }
        })
    }
}

/// 按设计 §7.4 顺序探测本机可用浏览器：`EWE_CHROMIUM` → macOS → Windows → Linux。
pub fn detect_browser() -> Option<PathBuf> {
    let env_override = std::env::var("EWE_CHROMIUM").ok();
    let path_env = std::env::var_os("PATH");
    detect_browser_in(
        env_override.as_deref(),
        path_env.as_deref(),
        &platform_static_candidates(),
        platform_path_names(),
    )
}

fn detect_browser_in(
    env_override: Option<&str>,
    path_env: Option<&OsStr>,
    static_candidates: &[PathBuf],
    path_names: &[&str],
) -> Option<PathBuf> {
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = PathBuf::from(raw);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        if candidate.components().count() == 1
            && let Some(found) = find_in_path(raw, path_env)
        {
            return Some(found);
        }
        // 显式指定了无效 `EWE_CHROMIUM` 时不静默回退到系统浏览器。
        return None;
    }

    for candidate in static_candidates {
        if is_executable(candidate) {
            return Some(candidate.clone());
        }
    }

    for name in path_names {
        if let Some(found) = find_in_path(name, path_env) {
            return Some(found);
        }
    }
    None
}

fn platform_static_candidates() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        vec![
            PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            PathBuf::from("/Applications/Chromium.app/Contents/MacOS/Chromium"),
            PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
        ]
    }
    #[cfg(target_os = "windows")]
    {
        let mut out = Vec::new();
        for (env_key, rel) in [
            ("ProgramFiles", r"Google\Chrome\Application\chrome.exe"),
            ("ProgramFiles(x86)", r"Google\Chrome\Application\chrome.exe"),
            ("LocalAppData", r"Google\Chrome\Application\chrome.exe"),
            (
                "ProgramFiles(x86)",
                r"Microsoft\Edge\Application\msedge.exe",
            ),
            ("ProgramFiles", r"Microsoft\Edge\Application\msedge.exe"),
        ] {
            if let Some(base) = std::env::var_os(env_key) {
                out.push(PathBuf::from(base).join(rel));
            }
        }
        out
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Vec::new()
    }
}

fn platform_path_names() -> &'static [&'static str] {
    #[cfg(target_os = "macos")]
    {
        &["chromium", "google-chrome", "microsoft-edge"]
    }
    #[cfg(target_os = "windows")]
    {
        &["chrome.exe", "chromium.exe", "msedge.exe"]
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        &[
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
            "microsoft-edge",
        ]
    }
}

fn find_in_path(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let path_env = path_env?;
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn append_bounded_utf8(dst: &mut String, src: &str, max_bytes: usize) {
    if dst.len() >= max_bytes {
        return;
    }
    let remain = max_bytes - dst.len();
    let end = src.floor_char_boundary(src.len().min(remain));
    dst.push_str(&src[..end]);
}

fn sanitize_text(input: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_len));
    let mut prev_ws = false;
    for ch in input.chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_owned()
}

/// 显式识别企业/受管策略禁用远程调试的错误输出。
pub(crate) fn classify_managed_policy_error(stderr: &str) -> Option<String> {
    const PATTERNS: &[&str] = &[
        "devtools remote debugging is disallowed",
        "remotedebuggingallowed",
        "remote debugging is disallowed",
        "remote debugging is not allowed",
        "disallowed by the system admin",
        "devtools remote debugging requires a non-default data directory",
    ];
    for line in stderr.lines() {
        let lower = line.to_ascii_lowercase();
        if PATTERNS.iter().any(|p| lower.contains(p)) {
            return Some(sanitize_text(line, 240));
        }
    }
    None
}

/// 从浏览器 stderr 行中提取仅限本机回环的 DevTools WebSocket URL。
fn extract_loopback_ws_url(line: &str) -> Option<String> {
    let (_, rest) = line.split_once("DevTools listening on ")?;
    let url = rest.trim().split_whitespace().next()?;
    let after_scheme = url.strip_prefix("ws://")?;
    if after_scheme.contains('@') || after_scheme.chars().any(char::is_control) {
        return None;
    }
    let (host_port, path) = after_scheme.split_once('/')?;
    if path.is_empty() {
        return None;
    }
    let port_str = host_port
        .strip_prefix("127.0.0.1:")
        .or_else(|| host_port.strip_prefix("[::1]:"))?;
    let port: u16 = port_str.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some(url.to_owned())
}

fn parse_png_dimensions(png: &[u8]) -> Result<(u32, u32), CdpError> {
    const MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if png.len() < 24 || &png[..8] != MAGIC || &png[12..16] != b"IHDR" {
        return Err(CdpError::Protocol(
            "invalid PNG payload from browser".into(),
        ));
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    if width == 0 || height == 0 {
        return Err(CdpError::Protocol("zero-dimension PNG from browser".into()));
    }
    Ok((width, height))
}

/// 同步清理句柄：保证在超时、断连或 `Server::drop` 时立刻回收整个进程组与临时目录。
struct ProcessGuard {
    pid: Option<u32>,
    #[cfg(windows)]
    job: Option<usize>,
    user_data_dir: PathBuf,
}

#[cfg(windows)]
fn attach_windows_kill_on_close_job(pid: u32) -> Option<usize> {
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };
    if pid == 0 {
        return None;
    }
    unsafe {
        let job = CreateJobObjectW(null_mut(), null_mut());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            let _ = CloseHandle(job);
            return None;
        }
        let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        if proc_handle.is_null() {
            let _ = CloseHandle(job);
            return None;
        }
        let assigned = AssignProcessToJobObject(job, proc_handle);
        let _ = CloseHandle(proc_handle);
        if assigned == 0 {
            let _ = CloseHandle(job);
            return None;
        }
        Some(job as usize)
    }
}

impl ProcessGuard {
    fn new(pid: u32, user_data_dir: PathBuf) -> Self {
        Self {
            pid: Some(pid),
            #[cfg(windows)]
            job: attach_windows_kill_on_close_job(pid),
            user_data_dir,
        }
    }

    fn terminate(&mut self) {
        #[cfg(windows)]
        if let Some(raw_job) = self.job.take() {
            unsafe {
                use std::ffi::c_void;
                use windows_sys::Win32::Foundation::CloseHandle;
                use windows_sys::Win32::System::JobObjects::TerminateJobObject;
                let job = raw_job as *mut c_void;
                let _ = TerminateJobObject(job, 1);
                let _ = CloseHandle(job);
            }
        }
        if let Some(pid) = self.pid.take() {
            #[cfg(unix)]
            if let Ok(raw) = i32::try_from(pid)
                && let Some(pgid) = rustix::process::Pid::from_raw(raw)
            {
                let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
                let _ = rustix::process::kill_process(pgid, rustix::process::Signal::KILL);
            }
            #[cfg(windows)]
            unsafe {
                use windows_sys::Win32::Foundation::CloseHandle;
                use windows_sys::Win32::System::Threading::{
                    OpenProcess, PROCESS_TERMINATE, TerminateProcess,
                };
                let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if !handle.is_null() {
                    let _ = TerminateProcess(handle, 1);
                    let _ = CloseHandle(handle);
                }
            }
            #[cfg(not(any(unix, windows)))]
            let _ = pid;
        }
        for attempt in 0..6 {
            match std::fs::remove_dir_all(&self.user_data_dir) {
                Ok(()) => break,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) if attempt < 5 => {
                    // Windows 上进程树终止后内核释放 profile 句柄存在短暂延迟
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(_) => break,
            }
        }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Clone, Debug)]
struct ChildIframeSession {
    session_id: String,
    url: String,
}

#[derive(Clone)]
struct SessionRuntime {
    policy: FetchPolicy,
    diagnostics: Arc<Mutex<VecDeque<BrowserDiagnostic>>>,
    load_gen: Arc<AtomicU64>,
    load_notify: Arc<Notify>,
    child_iframes: Arc<Mutex<Vec<ChildIframeSession>>>,
}

impl SessionRuntime {
    fn push_diagnostic(&self, diag: BrowserDiagnostic) {
        let mut q = self.diagnostics.lock().unwrap();
        if q.len() >= MAX_DIAGNOSTICS {
            q.pop_front();
        }
        q.push_back(diag);
    }
}

enum DriverMsg {
    Command {
        id: u64,
        session_id: Option<String>,
        method: String,
        params: Value,
        reply: oneshot::Sender<Result<Value, CdpError>>,
    },
    RegisterSession {
        session_id: String,
        runtime: SessionRuntime,
    },
    UnregisterSession {
        session_id: String,
    },
}

struct BrowserHandle {
    tx: mpsc::Sender<DriverMsg>,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    guard: Arc<Mutex<ProcessGuard>>,
    child: AsyncMutex<Option<Child>>,
    driver_task: tokio::task::JoinHandle<()>,
    stderr_task: tokio::task::JoinHandle<()>,
}

impl BrowserHandle {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.driver_task.is_finished()
    }

    async fn send(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        op: &'static str,
        op_timeout: Duration,
    ) -> Result<Value, CdpError> {
        if !self.is_alive() {
            return Err(CdpError::Protocol("cdp browser connection closed".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel();
        let msg = DriverMsg::Command {
            id,
            session_id: session_id.map(str::to_owned),
            method: method.to_owned(),
            params,
            reply: reply_tx,
        };
        self.tx
            .send(msg)
            .await
            .map_err(|_| CdpError::Protocol("cdp driver channel closed".into()))?;
        match timeout(op_timeout, reply_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(CdpError::Protocol("cdp response channel dropped".into())),
            Err(_) => Err(CdpError::Timeout(op)),
        }
    }

    async fn register_session(
        &self,
        session_id: String,
        runtime: SessionRuntime,
    ) -> Result<(), CdpError> {
        self.tx
            .send(DriverMsg::RegisterSession {
                session_id,
                runtime,
            })
            .await
            .map_err(|_| CdpError::Protocol("cdp driver channel closed".into()))
    }

    async fn unregister_session(&self, session_id: String) {
        let _ = self
            .tx
            .send(DriverMsg::UnregisterSession { session_id })
            .await;
    }

    fn terminate_sync(&self) {
        self.alive.store(false, Ordering::Release);
        self.driver_task.abort();
        self.stderr_task.abort();
        self.guard.lock().unwrap().terminate();
    }

    async fn shutdown(&self) {
        self.terminate_sync();
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.start_kill();
            let _ = timeout(Duration::from_secs(2), child.wait()).await;
        }
    }
}

/// 懒启动的无头浏览器与 CDP 会话管理器。
pub struct CdpManager {
    binary_override: Option<PathBuf>,
    timeouts: CdpTimeouts,
    browser: AsyncMutex<Option<Arc<BrowserHandle>>>,
    /// 与 `browser` 同步维护，供同步 `Drop` 在无 async 上下文时立即回收进程组。
    active_guard: Mutex<Option<Arc<Mutex<ProcessGuard>>>>,
}

impl Default for CdpManager {
    fn default() -> Self {
        Self::new(None, CdpTimeouts::default())
    }
}

impl CdpManager {
    pub fn new(binary_override: Option<PathBuf>, timeouts: CdpTimeouts) -> Self {
        Self {
            binary_override,
            timeouts,
            browser: AsyncMutex::new(None),
            active_guard: Mutex::new(None),
        }
    }

    pub(crate) fn browser_path(&self) -> Option<PathBuf> {
        if let Some(path) = &self.binary_override {
            return is_executable(path).then(|| path.clone());
        }
        detect_browser()
    }

    /// 同步回收当前活跃浏览器进程组与临时 profile 目录（适用于 `Server::drop`）。
    pub(crate) fn shutdown_sync(&self) {
        if let Some(guard) = self.active_guard.lock().unwrap().take() {
            guard.lock().unwrap().terminate();
        }
        if let Ok(mut slot) = self.browser.try_lock()
            && let Some(handle) = slot.take()
        {
            handle.terminate_sync();
        }
    }

    /// 异步回收并等待子进程退出（避免僵尸进程）。
    pub async fn shutdown(&self) {
        let handle = self.browser.lock().await.take();
        *self.active_guard.lock().unwrap() = None;
        if let Some(handle) = handle {
            handle.shutdown().await;
        }
    }

    async fn reset_browser(&self, expected: &Arc<BrowserHandle>) {
        let mut slot = self.browser.lock().await;
        if slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, expected)) {
            let handle = slot.take().unwrap();
            *self.active_guard.lock().unwrap() = None;
            drop(slot);
            handle.shutdown().await;
        }
    }

    async fn ensure_browser(&self) -> Result<Arc<BrowserHandle>, CdpError> {
        let mut slot = self.browser.lock().await;
        if let Some(existing) = slot.as_ref() {
            if existing.is_alive() {
                return Ok(existing.clone());
            }
            let dead = slot.take().unwrap();
            *self.active_guard.lock().unwrap() = None;
            dead.shutdown().await;
        }

        let binary = self.browser_path().ok_or(CdpError::BrowserNotFound)?;
        let handle = Arc::new(launch_browser(&binary, self.timeouts).await?);
        *self.active_guard.lock().unwrap() = Some(handle.guard.clone());
        *slot = Some(handle.clone());
        Ok(handle)
    }

    /// 创建一个隔离的 `BrowserContext` + 页面会话，并启用 `Fetch.enable` 白名单、`Runtime`/`Log` 捕获与视口。
    pub async fn open_isolated_page(
        self: &Arc<Self>,
        policy: FetchPolicy,
        viewport: Viewport,
    ) -> Result<CdpPage, CdpError> {
        let viewport = viewport.validate()?;
        let browser = self.ensure_browser().await?;
        let res = open_page_on_browser(
            self.clone(),
            browser.clone(),
            policy,
            viewport,
            self.timeouts,
        )
        .await;
        if let Err(err) = &res
            && matches!(err, CdpError::Timeout(_) | CdpError::Protocol(_))
        {
            self.reset_browser(&browser).await;
        }
        res
    }
}

impl Drop for CdpManager {
    fn drop(&mut self) {
        self.shutdown_sync();
    }
}

async fn open_page_on_browser(
    manager: Arc<CdpManager>,
    browser: Arc<BrowserHandle>,
    policy: FetchPolicy,
    viewport: Viewport,
    timeouts: CdpTimeouts,
) -> Result<CdpPage, CdpError> {
    let ctx_val = browser
        .send(
            None,
            "Target.createBrowserContext",
            json!({ "disposeOnDetach": true }),
            "create_context",
            timeouts.command,
        )
        .await?;
    let context_id = ctx_val["browserContextId"]
        .as_str()
        .ok_or_else(|| CdpError::Protocol("missing browserContextId".into()))?
        .to_owned();

    let mut registered_session: Option<String> = None;
    let setup = async {
        let target_val = browser
            .send(
                None,
                "Target.createTarget",
                json!({
                    "url": "about:blank",
                    "browserContextId": context_id,
                    "width": viewport.width,
                    "height": viewport.height,
                }),
                "create_target",
                timeouts.command,
            )
            .await?;
        let target_id = target_val["targetId"]
            .as_str()
            .ok_or_else(|| CdpError::Protocol("missing targetId".into()))?
            .to_owned();

        let attach_val = browser
            .send(
                None,
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
                "attach_target",
                timeouts.command,
            )
            .await?;
        let session_id = attach_val["sessionId"]
            .as_str()
            .ok_or_else(|| CdpError::Protocol("missing sessionId".into()))?
            .to_owned();

        let diagnostics = Arc::new(Mutex::new(VecDeque::new()));
        let load_gen = Arc::new(AtomicU64::new(0));
        let load_notify = Arc::new(Notify::new());
        let child_iframes = Arc::new(Mutex::new(Vec::new()));
        browser
            .register_session(
                session_id.clone(),
                SessionRuntime {
                    policy: policy.clone(),
                    diagnostics: diagnostics.clone(),
                    load_gen: load_gen.clone(),
                    load_notify: load_notify.clone(),
                    child_iframes: child_iframes.clone(),
                },
            )
            .await?;
        registered_session = Some(session_id.clone());

        // 首条 `Page.enable` 会触发浏览器冷启动首个 Renderer 进程（Windows Edge 新 profile
        // 实测可达 ~9s），使用启动预算上限而非短命令超时，避免首帧误报超时。
        let domain_timeout = timeouts.command.max(timeouts.launch);
        for method in [
            "Page.enable",
            "Runtime.enable",
            "Log.enable",
            "DOM.enable",
            "CSS.enable",
        ] {
            browser
                .send(
                    Some(&session_id),
                    method,
                    json!({}),
                    "enable_domain",
                    domain_timeout,
                )
                .await?;
        }

        browser
            .send(
                Some(&session_id),
                "Fetch.enable",
                json!({ "patterns": [{ "urlPattern": "*" }] }),
                "enable_fetch",
                timeouts.command,
            )
            .await?;

        browser
            .send(
                Some(&session_id),
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": viewport.width,
                    "height": viewport.height,
                    "deviceScaleFactor": viewport.device_scale_factor,
                    "mobile": false,
                }),
                "set_viewport",
                timeouts.command,
            )
            .await?;

        Ok::<_, CdpError>(CdpPage {
            manager: manager.clone(),
            browser: browser.clone(),
            context_id: context_id.clone(),
            target_id,
            session_id,
            policy,
            viewport: Mutex::new(viewport),
            diagnostics,
            load_gen,
            load_notify,
            child_iframes,
            timeouts,
            closed: false,
        })
    }
    .await;

    if setup.is_err() {
        if let Some(sid) = registered_session {
            browser.unregister_session(sid).await;
        }
        let _ = browser
            .send(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": context_id }),
                "dispose_context",
                timeouts.close,
            )
            .await;
    }
    setup
}

/// 单个隔离 `BrowserContext` 内的受限 CDP 页面会话。
pub struct CdpPage {
    manager: Arc<CdpManager>,
    browser: Arc<BrowserHandle>,
    context_id: String,
    target_id: String,
    session_id: String,
    policy: FetchPolicy,
    viewport: Mutex<Viewport>,
    diagnostics: Arc<Mutex<VecDeque<BrowserDiagnostic>>>,
    load_gen: Arc<AtomicU64>,
    load_notify: Arc<Notify>,
    child_iframes: Arc<Mutex<Vec<ChildIframeSession>>>,
    timeouts: CdpTimeouts,
    closed: bool,
}

impl CdpPage {
    async fn send_checked(
        &self,
        method: &str,
        params: Value,
        op: &'static str,
        op_timeout: Duration,
    ) -> Result<Value, CdpError> {
        let res = self
            .browser
            .send(Some(&self.session_id), method, params, op, op_timeout)
            .await;
        if let Err(err) = &res
            && matches!(err, CdpError::Timeout(_) | CdpError::Protocol(_))
        {
            self.manager.reset_browser(&self.browser).await;
        }
        res
    }

    /// 导航到受白名单放行的目标 URL，并有界等待 `Page.loadEventFired`。
    pub async fn navigate(&self, url: &str) -> Result<(), CdpError> {
        if !self.policy.is_allowed(url) {
            return Err(CdpError::UrlBlocked(sanitize_text(url, 200)));
        }
        let before = self.load_gen.load(Ordering::Acquire);
        let notified = self.load_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let nav = self
            .send_checked(
                "Page.navigate",
                json!({ "url": url }),
                "navigate",
                self.timeouts.navigate,
            )
            .await?;
        if let Some(err_text) = nav["errorText"].as_str() {
            return Err(CdpError::Protocol(format!(
                "navigation failed: {}",
                sanitize_text(err_text, 160)
            )));
        }

        let wait_res = timeout(self.timeouts.navigate, async {
            loop {
                if self.load_gen.load(Ordering::Acquire) > before {
                    return Ok::<(), CdpError>(());
                }
                if !self.browser.is_alive() {
                    return Err(CdpError::Protocol(
                        "browser disconnected during navigate".into(),
                    ));
                }
                notified.as_mut().await;
                notified.set(self.load_notify.notified());
                notified.as_mut().enable();
            }
        })
        .await;

        match wait_res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                self.manager.reset_browser(&self.browser).await;
                Err(err)
            }
            Err(_) => {
                self.manager.reset_browser(&self.browser).await;
                Err(CdpError::Timeout("navigate"))
            }
        }
    }

    /// 按受限 `clip` 截取 PNG 并校验字节与分辨率上限。
    pub async fn capture_screenshot(&self, clip: ScreenshotClip) -> Result<Screenshot, CdpError> {
        let clip = clip.validate()?;
        let res = self
            .send_checked(
                "Page.captureScreenshot",
                json!({
                    "format": "png",
                    "fromSurface": true,
                    "captureBeyondViewport": false,
                    "clip": {
                        "x": clip.x,
                        "y": clip.y,
                        "width": clip.width,
                        "height": clip.height,
                        "scale": clip.scale,
                    }
                }),
                "screenshot",
                self.timeouts.screenshot,
            )
            .await?;

        let b64 = res["data"]
            .as_str()
            .ok_or_else(|| CdpError::Protocol("missing screenshot data".into()))?;
        // base64 膨胀约 4/3，先做上限预检避免分配超大缓冲
        if b64.len() > (MAX_SCREENSHOT_BYTES * 4 / 3) + 16 {
            return Err(CdpError::ImageTooLarge(b64.len() * 3 / 4));
        }
        let png = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|_| CdpError::Protocol("invalid base64 screenshot payload".into()))?;
        if png.len() > MAX_SCREENSHOT_BYTES {
            return Err(CdpError::ImageTooLarge(png.len()));
        }
        let (width, height) = parse_png_dimensions(&png)?;
        if width as f64 > MAX_CLIP_EDGE
            || height as f64 > MAX_CLIP_EDGE
            || (width as u64) * (height as u64) > MAX_CLIP_PIXELS as u64
        {
            return Err(CdpError::InvalidClip(format!(
                "captured image dimensions {width}x{height} exceed limits"
            )));
        }
        Ok(Screenshot { png, width, height })
    }

    /// 仅通过只读 CDP `DOM` / `CSS` 域查询固定 `[data-testid="..."]` 节点的文本与真实可见性（绝不执行 JS）。
    pub async fn query_test_id(&self, test_id: &str) -> Result<DomNodeObservation, CdpError> {
        if test_id.is_empty()
            || test_id.len() > 128
            || !test_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        {
            return Err(CdpError::InvalidClip("invalid test_id".into()));
        }
        let doc = self
            .send_checked(
                "DOM.getDocument",
                json!({ "depth": 0 }),
                "dom_get_document",
                self.timeouts.command,
            )
            .await?;
        let root_id = doc["root"]["nodeId"]
            .as_i64()
            .ok_or_else(|| CdpError::Protocol("missing DOM root nodeId".into()))?;
        let selector = format!("[data-testid=\"{test_id}\"]");
        let matched = self
            .send_checked(
                "DOM.querySelectorAll",
                json!({ "nodeId": root_id, "selector": selector }),
                "dom_query_selector_all",
                self.timeouts.command,
            )
            .await?;
        let node_ids = matched["nodeIds"]
            .as_array()
            .ok_or_else(|| CdpError::Protocol("missing nodeIds array".into()))?;
        if node_ids.is_empty() {
            return Ok(DomNodeObservation {
                match_count: 0,
                text: None,
                visible: false,
            });
        }
        if node_ids.len() > 1 {
            return Ok(DomNodeObservation {
                match_count: node_ids.len(),
                text: None,
                visible: false,
            });
        }
        let Some(node_id) = node_ids[0].as_i64() else {
            return Err(CdpError::Protocol("invalid nodeId".into()));
        };

        let described = self
            .send_checked(
                "DOM.describeNode",
                json!({ "nodeId": node_id, "depth": -1, "pierce": true }),
                "dom_describe_node",
                self.timeouts.command,
            )
            .await?;
        let mut text = String::new();
        collect_dom_text(&described["node"], &mut text);
        let text = text.trim().to_owned();

        // `DOM.getBoxModel` 对 `display: none` / 离屏节点返回正常协议错误，不能因此重置浏览器。
        let box_visible = match self
            .browser
            .send(
                Some(&self.session_id),
                "DOM.getBoxModel",
                json!({ "nodeId": node_id }),
                "dom_box_model",
                self.timeouts.command,
            )
            .await
        {
            Ok(val) => {
                let vp = *self.viewport.lock().unwrap();
                box_intersects_viewport(&val["model"]["border"], vp)
            }
            Err(CdpError::Timeout(op)) => {
                self.manager.reset_browser(&self.browser).await;
                return Err(CdpError::Timeout(op));
            }
            Err(_) => false,
        };

        let style_visible = if box_visible {
            match self
                .browser
                .send(
                    Some(&self.session_id),
                    "CSS.getComputedStyleForNode",
                    json!({ "nodeId": node_id }),
                    "css_computed_style",
                    self.timeouts.command,
                )
                .await
            {
                Ok(val) => computed_style_is_visible(&val["computedStyle"]),
                Err(CdpError::Timeout(op)) => {
                    self.manager.reset_browser(&self.browser).await;
                    return Err(CdpError::Timeout(op));
                }
                Err(_) => false,
            }
        } else {
            false
        };

        Ok(DomNodeObservation {
            match_count: 1,
            text: Some(text),
            visible: box_visible && style_visible,
        })
    }

    pub fn diagnostics(&self) -> Vec<BrowserDiagnostic> {
        self.diagnostics.lock().unwrap().iter().cloned().collect()
    }

    /// 为 `--dev-defaults` 单树工作台开启子 iframe 自动附加（捕获 `app-frame.html` 的异常、Fetch 策略与 DOM）。
    pub async fn enable_iframe_auto_attach(&self) -> Result<(), CdpError> {
        self.send_checked(
            "Target.setAutoAttach",
            json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": false,
                "flatten": true,
            }),
            "set_auto_attach",
            self.timeouts.command,
        )
        .await?;
        Ok(())
    }

    /// 统计顶层页面中的 `<iframe>` 数量（只读 DOM 查询，不执行 JS）。
    pub async fn iframe_count(&self) -> Result<usize, CdpError> {
        let doc = self
            .send_checked(
                "DOM.getDocument",
                json!({ "depth": 0 }),
                "dom_get_document",
                self.timeouts.command,
            )
            .await?;
        let root_id = doc["root"]["nodeId"]
            .as_i64()
            .ok_or_else(|| CdpError::Protocol("missing DOM root nodeId".into()))?;
        let matched = self
            .send_checked(
                "DOM.querySelectorAll",
                json!({ "nodeId": root_id, "selector": "iframe" }),
                "dom_query_selector_all",
                self.timeouts.command,
            )
            .await?;
        Ok(matched["nodeIds"].as_array().map_or(0, Vec::len))
    }

    fn app_frame_session_id(&self) -> Option<String> {
        let guard = self.child_iframes.lock().unwrap();
        guard
            .iter()
            .find(|c| c.url.contains("/app-frame.html"))
            .or_else(|| guard.first())
            .map(|c| c.session_id.clone())
    }

    async fn iframe_origin_offset(&self) -> (f64, f64) {
        let Ok(doc) = self
            .browser
            .send(
                Some(&self.session_id),
                "DOM.getDocument",
                json!({ "depth": 0 }),
                "dom_get_document",
                self.timeouts.command,
            )
            .await
        else {
            return (0.0, 0.0);
        };
        let Some(root_id) = doc["root"]["nodeId"].as_i64() else {
            return (0.0, 0.0);
        };
        let Ok(q) = self
            .browser
            .send(
                Some(&self.session_id),
                "DOM.querySelector",
                json!({ "nodeId": root_id, "selector": "iframe" }),
                "dom_query_selector",
                self.timeouts.command,
            )
            .await
        else {
            return (0.0, 0.0);
        };
        let Some(node_id) = q["nodeId"].as_i64().filter(|&id| id > 0) else {
            return (0.0, 0.0);
        };
        let Ok(bm) = self
            .browser
            .send(
                Some(&self.session_id),
                "DOM.getBoxModel",
                json!({ "nodeId": node_id }),
                "dom_box_model",
                self.timeouts.command,
            )
            .await
        else {
            return (0.0, 0.0);
        };
        quad_origin(&bm["model"]["border"]).unwrap_or((0.0, 0.0))
    }

    async fn query_test_id_in_session(
        &self,
        session_id: &str,
        test_id: &str,
    ) -> Result<(DomNodeObservation, Option<(i64, f64, f64)>), CdpError> {
        if test_id.is_empty()
            || test_id.len() > 128
            || !test_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        {
            return Err(CdpError::InvalidClip("invalid test_id".into()));
        }
        let doc = self
            .browser
            .send(
                Some(session_id),
                "DOM.getDocument",
                json!({ "depth": 0 }),
                "dom_get_document",
                self.timeouts.command,
            )
            .await?;
        let root_id = doc["root"]["nodeId"]
            .as_i64()
            .ok_or_else(|| CdpError::Protocol("missing DOM root nodeId".into()))?;
        let selector = format!("[data-testid=\"{test_id}\"]");
        let matched = self
            .browser
            .send(
                Some(session_id),
                "DOM.querySelectorAll",
                json!({ "nodeId": root_id, "selector": selector }),
                "dom_query_selector_all",
                self.timeouts.command,
            )
            .await?;
        let node_ids = matched["nodeIds"]
            .as_array()
            .ok_or_else(|| CdpError::Protocol("missing nodeIds array".into()))?;
        if node_ids.is_empty() {
            return Ok((
                DomNodeObservation {
                    match_count: 0,
                    text: None,
                    visible: false,
                },
                None,
            ));
        }
        if node_ids.len() > 1 {
            return Ok((
                DomNodeObservation {
                    match_count: node_ids.len(),
                    text: None,
                    visible: false,
                },
                None,
            ));
        }
        let Some(node_id) = node_ids[0].as_i64() else {
            return Err(CdpError::Protocol("invalid nodeId".into()));
        };
        let described = self
            .browser
            .send(
                Some(session_id),
                "DOM.describeNode",
                json!({ "nodeId": node_id, "depth": -1, "pierce": true }),
                "dom_describe_node",
                self.timeouts.command,
            )
            .await?;
        let mut text = String::new();
        collect_dom_text(&described["node"], &mut text);
        let text = text.trim().to_owned();

        let (box_visible, center) = match self
            .browser
            .send(
                Some(session_id),
                "DOM.getBoxModel",
                json!({ "nodeId": node_id }),
                "dom_box_model",
                self.timeouts.command,
            )
            .await
        {
            Ok(val) => {
                let vp = *self.viewport.lock().unwrap();
                let vis = box_intersects_viewport(&val["model"]["border"], vp);
                let ctr = quad_center(&val["model"]["border"]);
                (vis, ctr)
            }
            Err(CdpError::Timeout(op)) => {
                self.manager.reset_browser(&self.browser).await;
                return Err(CdpError::Timeout(op));
            }
            Err(_) => (false, None),
        };

        let style_visible = if box_visible {
            match self
                .browser
                .send(
                    Some(session_id),
                    "CSS.getComputedStyleForNode",
                    json!({ "nodeId": node_id }),
                    "css_computed_style",
                    self.timeouts.command,
                )
                .await
            {
                Ok(val) => computed_style_is_visible(&val["computedStyle"]),
                Err(CdpError::Timeout(op)) => {
                    self.manager.reset_browser(&self.browser).await;
                    return Err(CdpError::Timeout(op));
                }
                Err(_) => false,
            }
        } else {
            false
        };

        let visible = box_visible && style_visible;
        Ok((
            DomNodeObservation {
                match_count: 1,
                text: Some(text),
                visible,
            },
            center.map(|(cx, cy)| (node_id, cx, cy)),
        ))
    }

    /// 严格在单树 `app-frame.html` 沙箱子 iframe 内查询 `[data-testid="..."]`，绝不触碰顶层 `#trusted-approval-bar`。
    pub async fn query_app_frame_test_id(
        &self,
        test_id: &str,
    ) -> Result<DomNodeObservation, CdpError> {
        let Some(child_sid) = self.app_frame_session_id() else {
            return Ok(DomNodeObservation {
                match_count: 0,
                text: None,
                visible: false,
            });
        };
        let (obs, _) = self.query_test_id_in_session(&child_sid, test_id).await?;
        Ok(obs)
    }

    /// 严格在 `app-frame.html` 子 iframe 内点击可见的 `[data-testid="..."]` 控件（经只读 DOM + `Input.dispatchMouseEvent`）。
    pub async fn click_app_frame_test_id(&self, test_id: &str) -> Result<bool, CdpError> {
        let Some(child_sid) = self.app_frame_session_id() else {
            return Ok(false);
        };
        let (obs, hit) = self.query_test_id_in_session(&child_sid, test_id).await?;
        let Some((_, cx, cy)) = hit.filter(|_| obs.match_count == 1 && obs.visible) else {
            return Ok(false);
        };
        let (ox, oy) = self.iframe_origin_offset().await;
        let (x, y) = (ox + cx, oy + cy);
        for (ev_type, button, clicks) in [
            ("mouseMoved", "none", 0),
            ("mousePressed", "left", 1),
            ("mouseReleased", "left", 1),
        ] {
            self.send_checked(
                "Input.dispatchMouseEvent",
                json!({
                    "type": ev_type,
                    "x": x,
                    "y": y,
                    "button": button,
                    "clickCount": clicks,
                }),
                "dispatch_mouse",
                self.timeouts.command,
            )
            .await?;
        }
        Ok(true)
    }

    /// 严格在 `app-frame.html` 子 iframe 内聚焦 `[data-testid="..."]`（或其内部 `textarea, input`）并输入文本。
    pub async fn input_app_frame_test_id(
        &self,
        test_id: &str,
        text: &str,
    ) -> Result<bool, CdpError> {
        let Some(child_sid) = self.app_frame_session_id() else {
            return Ok(false);
        };
        let (obs, hit) = self.query_test_id_in_session(&child_sid, test_id).await?;
        let Some((node_id, cx, cy)) = hit.filter(|_| obs.match_count == 1 && obs.visible) else {
            return Ok(false);
        };
        let focus_node = self
            .browser
            .send(
                Some(&child_sid),
                "DOM.querySelector",
                json!({ "nodeId": node_id, "selector": "textarea, input" }),
                "dom_query_selector",
                self.timeouts.command,
            )
            .await
            .ok()
            .and_then(|v| v["nodeId"].as_i64())
            .filter(|&id| id > 0)
            .unwrap_or(node_id);

        let (ox, oy) = self.iframe_origin_offset().await;
        let (x, y) = (ox + cx, oy + cy);
        for (ev_type, button, clicks) in [
            ("mouseMoved", "none", 0),
            ("mousePressed", "left", 1),
            ("mouseReleased", "left", 1),
        ] {
            self.send_checked(
                "Input.dispatchMouseEvent",
                json!({
                    "type": ev_type,
                    "x": x,
                    "y": y,
                    "button": button,
                    "clickCount": clicks,
                }),
                "dispatch_mouse",
                self.timeouts.command,
            )
            .await?;
        }
        let _ = self
            .browser
            .send(
                Some(&child_sid),
                "DOM.focus",
                json!({ "nodeId": focus_node }),
                "dom_focus",
                self.timeouts.command,
            )
            .await;
        self.send_checked(
            "Input.insertText",
            json!({ "text": text }),
            "insert_text",
            self.timeouts.command,
        )
        .await?;
        Ok(true)
    }

    /// 发送受限白名单内的 UI 导航按键（`Escape` / `Enter` / `Tab` / `Backspace`）。
    pub async fn press_key(&self, key: &str) -> Result<(), CdpError> {
        let (code, vk) = match key {
            "Escape" => ("Escape", 27),
            "Enter" => ("Enter", 13),
            "Tab" => ("Tab", 9),
            "Backspace" => ("Backspace", 8),
            _ => return Err(CdpError::InvalidClip("unsupported key".into())),
        };
        for ev_type in ["keyDown", "keyUp"] {
            self.send_checked(
                "Input.dispatchKeyEvent",
                json!({
                    "type": ev_type,
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk,
                }),
                "dispatch_key",
                self.timeouts.command,
            )
            .await?;
        }
        Ok(())
    }

    /// 关闭页面并销毁隔离 `BrowserContext`；超时或断连时立即回收整个浏览器进程组。
    pub async fn close(mut self) -> Result<(), CdpError> {
        self.closed = true;
        let child_sids: Vec<String> = self
            .child_iframes
            .lock()
            .unwrap()
            .drain(..)
            .map(|c| c.session_id)
            .collect();
        for sid in child_sids {
            self.browser.unregister_session(sid).await;
        }
        self.browser
            .unregister_session(self.session_id.clone())
            .await;
        let close_target = self
            .browser
            .send(
                None,
                "Target.closeTarget",
                json!({ "targetId": self.target_id }),
                "close_target",
                self.timeouts.close,
            )
            .await;
        let dispose_ctx = self
            .browser
            .send(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": self.context_id }),
                "dispose_context",
                self.timeouts.close,
            )
            .await;
        if close_target.is_err() || dispose_ctx.is_err() {
            self.manager.reset_browser(&self.browser).await;
            return close_target.and(dispose_ctx).map(|_| ());
        }
        Ok(())
    }
}

impl Drop for CdpPage {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let browser = self.browser.clone();
        let session_id = self.session_id.clone();
        let target_id = self.target_id.clone();
        let context_id = self.context_id.clone();
        let close_timeout = self.timeouts.close;
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                browser.unregister_session(session_id).await;
                let _ = browser
                    .send(
                        None,
                        "Target.closeTarget",
                        json!({ "targetId": target_id }),
                        "close_target",
                        close_timeout,
                    )
                    .await;
                let _ = browser
                    .send(
                        None,
                        "Target.disposeBrowserContext",
                        json!({ "browserContextId": context_id }),
                        "dispose_context",
                        close_timeout,
                    )
                    .await;
            });
        }
    }
}

async fn launch_browser(binary: &Path, timeouts: CdpTimeouts) -> Result<BrowserHandle, CdpError> {
    let user_data_dir = std::env::temp_dir().join(format!("ewe-cdp-{}", Ulid::new()));
    create_private_dir(&user_data_dir).map_err(|e| CdpError::LaunchFailed(e.to_string()))?;

    let mut cmd = Command::new(binary);
    cmd.args([
        "--headless=new",
        "--remote-debugging-port=0",
        "--remote-debugging-address=127.0.0.1",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-sync",
        "--disable-extensions",
        "--disable-gpu",
        "--mute-audio",
        "--disable-dev-shm-usage",
    ])
    .arg(format!("--user-data-dir={}", user_data_dir.display()));

    #[cfg(target_os = "linux")]
    if rustix::process::geteuid().is_root() {
        // 容器内以 root 运行时 Chromium 默认拒绝启动沙箱；普通非 root 用户始终保留沙箱
        cmd.arg("--no-sandbox");
    }

    cmd.arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = {
        let mut attempts = 0;
        loop {
            match cmd.spawn() {
                Ok(c) => break c,
                Err(err) if err.raw_os_error() == Some(26) && attempts < 5 => {
                    // Linux 并发 fork/exec 窗口可能短暂触发 ETXTBSY（如并行测试刚写完脚本）
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => {
                    let _ = std::fs::remove_dir_all(&user_data_dir);
                    return Err(CdpError::LaunchFailed(sanitize_text(&err.to_string(), 200)));
                }
            }
        }
    };

    let pid = child.id().unwrap_or(0);
    let guard = Arc::new(Mutex::new(ProcessGuard::new(pid, user_data_dir)));
    let Some(stderr) = child.stderr.take() else {
        guard.lock().unwrap().terminate();
        return Err(CdpError::LaunchFailed("missing browser stderr pipe".into()));
    };

    let mut reader = BufReader::new(stderr);
    let mut collected_stderr = String::new();
    let ws_url = match timeout(timeouts.launch, async {
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => {
                    let status = child.wait().await.ok();
                    if let Some(policy_msg) = classify_managed_policy_error(&collected_stderr) {
                        return Err(CdpError::DebuggingDisabled(policy_msg));
                    }
                    let tail = sanitize_text(&collected_stderr, 240);
                    return Err(CdpError::LaunchFailed(format!(
                        "browser exited before DevTools ready ({status:?}): {tail}"
                    )));
                }
                Ok(_) => {
                    append_bounded_utf8(&mut collected_stderr, &line, MAX_STDERR_BYTES);
                    if let Some(policy_msg) = classify_managed_policy_error(&line) {
                        return Err(CdpError::DebuggingDisabled(policy_msg));
                    }
                    if let Some(url) = extract_loopback_ws_url(&line) {
                        return Ok(url);
                    }
                }
                Err(err) => {
                    return Err(CdpError::LaunchFailed(sanitize_text(&err.to_string(), 200)));
                }
            }
        }
    })
    .await
    {
        Ok(Ok(url)) => url,
        Ok(Err(err)) => {
            guard.lock().unwrap().terminate();
            let _ = child.start_kill();
            let _ = timeout(Duration::from_secs(1), child.wait()).await;
            return Err(err);
        }
        Err(_) => {
            guard.lock().unwrap().terminate();
            let _ = child.start_kill();
            let _ = timeout(Duration::from_secs(1), child.wait()).await;
            return Err(CdpError::Timeout("launch"));
        }
    };

    // 后台排空后续 stderr，避免子进程阻塞在写管道上
    let stderr_task = tokio::spawn(async move {
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            line.clear();
        }
    });

    let ws_stream = match timeout(timeouts.connect, tokio_tungstenite::connect_async(&ws_url)).await
    {
        Ok(Ok((stream, _))) => stream,
        Ok(Err(err)) => {
            stderr_task.abort();
            guard.lock().unwrap().terminate();
            let _ = child.start_kill();
            let _ = timeout(Duration::from_secs(1), child.wait()).await;
            return Err(CdpError::Protocol(format!(
                "websocket connect failed: {}",
                sanitize_text(&err.to_string(), 200)
            )));
        }
        Err(_) => {
            stderr_task.abort();
            guard.lock().unwrap().terminate();
            let _ = child.start_kill();
            let _ = timeout(Duration::from_secs(1), child.wait()).await;
            return Err(CdpError::Timeout("connect"));
        }
    };

    let (tx, rx) = mpsc::channel(DRIVER_OUTBOUND_CAP);
    let alive = Arc::new(AtomicBool::new(true));
    let driver_alive = alive.clone();
    let driver_task = tokio::spawn(run_ws_driver(ws_stream, rx, driver_alive));

    Ok(BrowserHandle {
        tx,
        next_id: AtomicU64::new(1),
        alive,
        guard,
        child: AsyncMutex::new(Some(child)),
        driver_task,
        stderr_task,
    })
}

async fn run_ws_driver<S>(
    ws_stream: tokio_tungstenite::WebSocketStream<S>,
    mut rx: mpsc::Receiver<DriverMsg>,
    alive: Arc<AtomicBool>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut sink, mut stream) = ws_stream.split();
    let mut pending: HashMap<u64, oneshot::Sender<Result<Value, CdpError>>> = HashMap::new();
    let mut sessions: HashMap<String, SessionRuntime> = HashMap::new();
    // Chromium 按有符号 32 位整数解析 CDP id；内部 Fetch 响应使用 1_000_000_000 起始段避免冲突
    let mut internal_id: u64 = 1_000_000_000;

    loop {
        tokio::select! {
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                match cmd {
                    DriverMsg::RegisterSession { session_id, runtime } => {
                        sessions.insert(session_id, runtime);
                    }
                    DriverMsg::UnregisterSession { session_id } => {
                        sessions.remove(&session_id);
                    }
                    DriverMsg::Command { id, session_id, method, params, reply } => {
                        let mut payload = json!({
                            "id": id,
                            "method": method,
                            "params": params,
                        });
                        if let Some(sid) = session_id {
                            payload["sessionId"] = Value::String(sid);
                        }
                        if sink.send(Message::Text(payload.to_string().into())).await.is_err() {
                            let _ = reply.send(Err(CdpError::Protocol("cdp websocket write failed".into())));
                            break;
                        }
                        pending.insert(id, reply);
                    }
                }
            }
            incoming = stream.next() => {
                let Some(frame) = incoming else { break };
                let msg = match frame {
                    Ok(Message::Text(txt)) => txt,
                    Ok(Message::Ping(data)) => {
                        let _ = sink.send(Message::Pong(data)).await;
                        continue;
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => continue,
                    Err(_) => break,
                };
                let Ok(val) = serde_json::from_str::<Value>(&msg) else {
                    continue;
                };
                if let Some(id) = val["id"].as_u64() {
                    if let Some(reply) = pending.remove(&id) {
                        if let Some(err) = val.get("error") {
                            let message = err["message"].as_str().unwrap_or("cdp error");
                            let _ = reply.send(Err(CdpError::Protocol(sanitize_text(message, 200))));
                        } else {
                            let _ = reply.send(Ok(val["result"].clone()));
                        }
                    }
                    continue;
                }
                let Some(method) = val["method"].as_str() else { continue };
                let Some(session_id) = val["sessionId"].as_str() else { continue };
                let Some(session) = sessions.get(session_id) else { continue };
                let params = &val["params"];

                match method {
                    "Target.attachedToTarget" => {
                        let target_type = params["targetInfo"]["type"].as_str().unwrap_or("");
                        if target_type != "iframe" {
                            continue;
                        }
                        let Some(child_sid) = params["sessionId"].as_str() else {
                            continue;
                        };
                        let url = params["targetInfo"]["url"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned();
                        let child_runtime = session.clone();
                        session
                            .child_iframes
                            .lock()
                            .unwrap()
                            .push(ChildIframeSession {
                                session_id: child_sid.to_owned(),
                                url,
                            });
                        sessions.insert(child_sid.to_owned(), child_runtime);
                        for (m, p) in [
                            ("DOM.enable", json!({})),
                            ("CSS.enable", json!({})),
                            ("Runtime.enable", json!({})),
                            ("Log.enable", json!({})),
                            (
                                "Fetch.enable",
                                json!({ "patterns": [{ "urlPattern": "*" }] }),
                            ),
                        ] {
                            internal_id += 1;
                            let payload = json!({
                                "id": internal_id,
                                "sessionId": child_sid,
                                "method": m,
                                "params": p,
                            });
                            if sink.send(Message::Text(payload.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    "Target.detachedFromTarget" => {
                        if let Some(child_sid) = params["sessionId"].as_str() {
                            session
                                .child_iframes
                                .lock()
                                .unwrap()
                                .retain(|c| c.session_id != child_sid);
                            sessions.remove(child_sid);
                        }
                    }
                    "Fetch.requestPaused" => {
                        let Some(request_id) = params["requestId"].as_str() else { continue };
                        let url = params["request"]["url"].as_str().unwrap_or("");
                        internal_id += 1;
                        let reply_payload = if session.policy.is_allowed(url) {
                            json!({
                                "id": internal_id,
                                "sessionId": session_id,
                                "method": "Fetch.continueRequest",
                                "params": { "requestId": request_id }
                            })
                        } else {
                            session.push_diagnostic(BrowserDiagnostic {
                                source: "fetch",
                                level: "error",
                                message: format!("blocked request: {}", sanitize_text(url, 180)),
                                url: Some(sanitize_text(url, 180)),
                                line: None,
                                column: None,
                            });
                            json!({
                                "id": internal_id,
                                "sessionId": session_id,
                                "method": "Fetch.failRequest",
                                "params": {
                                    "requestId": request_id,
                                    "errorReason": "BlockedByClient"
                                }
                            })
                        };
                        if sink.send(Message::Text(reply_payload.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    "Page.loadEventFired" => {
                        session.load_gen.fetch_add(1, Ordering::Release);
                        session.load_notify.notify_waiters();
                    }
                    "Runtime.exceptionThrown" => {
                        let details = &params["exceptionDetails"];
                        let text = details["exception"]["description"]
                            .as_str()
                            .or_else(|| details["text"].as_str())
                            .unwrap_or("uncaught runtime exception");
                        session.push_diagnostic(BrowserDiagnostic {
                            source: "runtime",
                            level: "error",
                            message: sanitize_text(text, 240),
                            url: details["url"].as_str().map(|s| sanitize_text(s, 180)),
                            line: details["lineNumber"].as_u64(),
                            column: details["columnNumber"].as_u64(),
                        });
                    }
                    "Runtime.consoleAPICalled" => {
                        let kind = params["type"].as_str().unwrap_or("");
                        let level = match kind {
                            "error" | "assert" => "error",
                            "warning" => "warning",
                            _ => continue,
                        };
                        let text = params["args"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|a| {
                                        a["value"]
                                            .as_str()
                                            .map(str::to_owned)
                                            .or_else(|| a["description"].as_str().map(str::to_owned))
                                            .or_else(|| (!a["value"].is_null()).then(|| a["value"].to_string()))
                                    })
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            })
                            .unwrap_or_default();
                        session.push_diagnostic(BrowserDiagnostic {
                            source: "console",
                            level,
                            message: sanitize_text(&text, 240),
                            url: None,
                            line: None,
                            column: None,
                        });
                    }
                    "Log.entryAdded" => {
                        let entry = &params["entry"];
                        let level = match entry["level"].as_str().unwrap_or("") {
                            "error" => "error",
                            "warning" => "warning",
                            _ => continue,
                        };
                        let text = entry["text"].as_str().unwrap_or("browser log error");
                        session.push_diagnostic(BrowserDiagnostic {
                            source: "log",
                            level,
                            message: sanitize_text(text, 240),
                            url: entry["url"].as_str().map(|s| sanitize_text(s, 180)),
                            line: entry["lineNumber"].as_u64(),
                            column: None,
                        });
                    }
                    _ => {}
                }
            }
        }
    }

    alive.store(false, Ordering::Release);
    for (_, reply) in pending.drain() {
        let _ = reply.send(Err(CdpError::Protocol("cdp websocket closed".into())));
    }
    for session in sessions.values() {
        session.load_notify.notify_waiters();
    }
}

fn collect_dom_text(node: &Value, out: &mut String) {
    if node["nodeType"].as_i64() == Some(3)
        && let Some(val) = node["nodeValue"].as_str()
    {
        out.push_str(val);
    }
    if let Some(children) = node["children"].as_array() {
        for child in children {
            collect_dom_text(child, out);
        }
    }
    if let Some(roots) = node["shadowRoots"].as_array() {
        for root in roots {
            collect_dom_text(root, out);
        }
    }
}

fn quad_origin(quad: &Value) -> Option<(f64, f64)> {
    let arr = quad.as_array()?;
    if arr.len() < 8 {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    for i in 0..4 {
        let x = arr[i * 2].as_f64()?;
        let y = arr[i * 2 + 1].as_f64()?;
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
    }
    Some((min_x, min_y))
}

fn quad_center(quad: &Value) -> Option<(f64, f64)> {
    let arr = quad.as_array()?;
    if arr.len() < 8 {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for i in 0..4 {
        let x = arr[i * 2].as_f64()?;
        let y = arr[i * 2 + 1].as_f64()?;
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    if max_x <= min_x || max_y <= min_y {
        return None;
    }
    Some(((min_x + max_x) / 2.0, (min_y + max_y) / 2.0))
}

fn box_intersects_viewport(quad: &Value, vp: Viewport) -> bool {
    let Some(arr) = quad.as_array() else {
        return false;
    };
    if arr.len() < 8 {
        return false;
    }
    let mut xs = [0.0f64; 4];
    let mut ys = [0.0f64; 4];
    for i in 0..4 {
        let (Some(x), Some(y)) = (arr[i * 2].as_f64(), arr[i * 2 + 1].as_f64()) else {
            return false;
        };
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        xs[i] = x;
        ys[i] = y;
    }
    let min_x = xs.into_iter().fold(f64::INFINITY, f64::min);
    let max_x = xs.into_iter().fold(f64::NEG_INFINITY, f64::max);
    let min_y = ys.into_iter().fold(f64::INFINITY, f64::min);
    let max_y = ys.into_iter().fold(f64::NEG_INFINITY, f64::max);
    let width = max_x - min_x;
    let height = max_y - min_y;
    width > 0.0
        && height > 0.0
        && max_x > 0.0
        && max_y > 0.0
        && min_x < vp.width as f64
        && min_y < vp.height as f64
}

fn computed_style_is_visible(styles: &Value) -> bool {
    let Some(arr) = styles.as_array() else {
        return true;
    };
    for prop in arr {
        let name = prop["name"].as_str().unwrap_or("");
        let value = prop["value"].as_str().unwrap_or("").trim();
        match name {
            "display" if value == "none" => return false,
            "visibility" if matches!(value, "hidden" | "collapse") => return false,
            "opacity" if value.parse::<f64>().is_ok_and(|o| o <= 0.0) => return false,
            _ => {}
        }
    }
    true
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    crate::drafts::files::mkdir(path).map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn make_fake_exec(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn browser_detection_respects_priority_and_override() {
        let root = std::env::temp_dir().join(format!("ewe-cdp-detect-{}", Ulid::new()));
        let bin_a = root.join("a");
        let bin_b = root.join("b");
        std::fs::create_dir_all(&bin_a).unwrap();
        std::fs::create_dir_all(&bin_b).unwrap();
        let override_exec = make_fake_exec(&bin_a, "custom-chrome", "#!/bin/sh\n");
        let static_exec = make_fake_exec(&bin_a, "static-chrome", "#!/bin/sh\n");
        let path_exec = make_fake_exec(&bin_b, "chromium", "#!/bin/sh\n");

        // 1. EWE_CHROMIUM 优先
        let found = detect_browser_in(
            Some(override_exec.to_str().unwrap()),
            Some(bin_b.as_os_str()),
            std::slice::from_ref(&static_exec),
            &["chromium"],
        );
        assert_eq!(found, Some(override_exec));

        // 2. 显式 EWE_CHROMIUM 指向不存在文件时不静默回退
        let missing = detect_browser_in(
            Some("/nonexistent/chrome-bin"),
            Some(bin_b.as_os_str()),
            std::slice::from_ref(&static_exec),
            &["chromium"],
        );
        assert_eq!(missing, None);

        // 3. 空 EWE_CHROMIUM 视为未设置，按静态候选 → PATH 顺序回退
        let from_static = detect_browser_in(
            Some("   "),
            Some(bin_b.as_os_str()),
            std::slice::from_ref(&static_exec),
            &["chromium"],
        );
        assert_eq!(from_static, Some(static_exec));

        let from_path = detect_browser_in(None, Some(bin_b.as_os_str()), &[], &["chromium"]);
        assert_eq!(from_path, Some(path_exec));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fetch_policy_dev_defaults_workbench_allows_app_and_blocks_dev_shell_and_external() {
        let policy = FetchPolicy::dev_defaults_workbench(18080);
        // 允许本机工作台主页面、沙箱帧、业务 API 与 NSH 静态资产
        assert!(policy.is_allowed("http://127.0.0.1:18080/"));
        assert!(policy.is_allowed("http://127.0.0.1:18080/app-frame.html"));
        assert!(policy.is_allowed("http://127.0.0.1:18080/api/app.js"));
        assert!(policy.is_allowed("http://127.0.0.1:18080/api/extensions?key=navigator"));
        assert!(policy.is_allowed("http://127.0.0.1:18080/nsh/nsh.wasm"));
        assert!(policy.is_allowed("http://127.0.0.1:18080/favicon.ico"));
        // 严格阻断一切 /__dev/*（顶层审批、配对、启用、信任与预览接口）及外网/跨端口/路径穿越
        assert!(!policy.is_allowed("http://127.0.0.1:18080/__dev/shell/approvals"));
        assert!(!policy.is_allowed("http://127.0.0.1:18080/__dev/shell/pair"));
        assert!(!policy.is_allowed("http://127.0.0.1:18080/__dev/shell/activate"));
        assert!(!policy.is_allowed("http://127.0.0.1:18080/__dev/shell/trust"));
        assert!(!policy.is_allowed("http://127.0.0.1:18080/__dev/preview.html?ticket=abc"));
        assert!(!policy.is_allowed("http://127.0.0.1:18080/__dev"));
        assert!(!policy.is_allowed("http://127.0.0.1:18081/"));
        assert!(!policy.is_allowed("https://example.com/"));
        assert!(!policy.is_allowed("http://127.0.0.1:18080/api/../__dev/shell/approvals"));
    }

    #[test]
    fn managed_policy_errors_and_loopback_ws_urls_are_strictly_classified() {
        let msg = classify_managed_policy_error(
            "[ERROR] DevTools remote debugging is disallowed by the system admin.\n",
        );
        assert!(msg.is_some());
        assert!(msg.unwrap().contains("disallowed by the system admin"));

        let policy_key = classify_managed_policy_error("Policy RemoteDebuggingAllowed=false");
        assert!(policy_key.is_some());

        assert!(
            classify_managed_policy_error(
                "DevTools listening on ws://127.0.0.1:9222/devtools/browser/abc"
            )
            .is_none()
        );

        assert_eq!(
            extract_loopback_ws_url(
                "DevTools listening on ws://127.0.0.1:43210/devtools/browser/1"
            ),
            Some("ws://127.0.0.1:43210/devtools/browser/1".into())
        );
        assert_eq!(
            extract_loopback_ws_url("DevTools listening on ws://[::1]:9222/devtools/browser/2"),
            Some("ws://[::1]:9222/devtools/browser/2".into())
        );
        // 拒绝非回环与畸形 URL
        assert!(
            extract_loopback_ws_url("DevTools listening on ws://0.0.0.0:9222/devtools/browser/1")
                .is_none()
        );
        assert!(
            extract_loopback_ws_url("DevTools listening on ws://127.0.0.1:9222@evil/x").is_none()
        );
        assert!(
            extract_loopback_ws_url("DevTools listening on ws://127.0.0.1:0/devtools/browser/1")
                .is_none()
        );
    }

    #[test]
    fn fetch_policy_blocks_external_business_and_traversal_urls() {
        let policy = FetchPolicy::loopback(8080, vec!["/__dev/".into(), "/nsh/".into()]);
        assert!(policy.is_allowed("http://127.0.0.1:8080/__dev/preview.html?ticket=abc"));
        assert!(policy.is_allowed("http://127.0.0.1:8080/nsh/nsh.js"));

        // 外网 / 协议 / 其他端口 / 用户信息伪造
        assert!(!policy.is_allowed("https://example.com/a.js"));
        assert!(!policy.is_allowed("http://127.0.0.1:8081/__dev/preview.html"));
        assert!(!policy.is_allowed("http://127.0.0.1:80801/__dev/preview.html"));
        assert!(!policy.is_allowed("http://127.0.0.1:8080@evil.com/__dev/preview.html"));
        assert!(!policy.is_allowed("http://localhost:8080/__dev/preview.html"));
        assert!(!policy.is_allowed("file:///etc/passwd"));
        assert!(!policy.is_allowed("ws://127.0.0.1:8080/ws"));

        // 业务端点与路径穿越
        assert!(!policy.is_allowed("http://127.0.0.1:8080/api/state"));
        assert!(!policy.is_allowed("http://127.0.0.1:8080/ws"));
        assert!(!policy.is_allowed("http://127.0.0.1:8080/__dev/../api/state"));
        assert!(!policy.is_allowed("http://127.0.0.1:8080/__dev/%2e%2e/api/state"));
        assert!(!policy.is_allowed("http://127.0.0.1:8080/index.html"));
    }

    #[test]
    fn screenshot_clip_and_png_validation_enforce_bounds() {
        assert!(
            ScreenshotClip {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
                scale: 1.0,
            }
            .validate()
            .is_ok()
        );
        // 超过 400 万像素预算
        assert!(
            ScreenshotClip {
                x: 0.0,
                y: 0.0,
                width: 3000.0,
                height: 3000.0,
                scale: 1.0,
            }
            .validate()
            .is_err()
        );
        assert!(
            ScreenshotClip {
                x: -1.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
                scale: 1.0,
            }
            .validate()
            .is_err()
        );
        assert!(parse_png_dimensions(b"not a png").is_err());

        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&320u32.to_be_bytes());
        png.extend_from_slice(&240u32.to_be_bytes());
        assert_eq!(parse_png_dimensions(&png).unwrap(), (320, 240));
    }

    #[test]
    fn dom_text_box_and_style_helpers_detect_visibility_and_nested_text() {
        let tree = json!({
            "nodeType": 1,
            "children": [
                {"nodeType": 1, "children": [{"nodeType": 3, "nodeValue": "会话 "}, {"nodeType": 3, "nodeValue": "3"}]}
            ]
        });
        let mut out = String::new();
        collect_dom_text(&tree, &mut out);
        assert_eq!(out, "会话 3");

        let vp = Viewport {
            width: 360,
            height: 640,
            device_scale_factor: 1.0,
        };
        assert!(box_intersects_viewport(
            &json!([10.0, 10.0, 120.0, 10.0, 120.0, 40.0, 10.0, 40.0]),
            vp
        ));
        assert!(!box_intersects_viewport(
            &json!([10.0, 10.0, 10.0, 10.0, 10.0, 40.0, 10.0, 40.0]),
            vp
        ));
        assert!(!box_intersects_viewport(
            &json!([400.0, 10.0, 500.0, 10.0, 500.0, 40.0, 400.0, 40.0]),
            vp
        ));

        assert!(computed_style_is_visible(&json!([
            {"name": "display", "value": "block"},
            {"name": "visibility", "value": "visible"},
            {"name": "opacity", "value": "1"}
        ])));
        assert!(!computed_style_is_visible(&json!([
            {"name": "opacity", "value": "0"}
        ])));
        assert!(!computed_style_is_visible(&json!([
            {"name": "visibility", "value": "hidden"}
        ])));
        assert!(!computed_style_is_visible(&json!([
            {"name": "display", "value": "none"}
        ])));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_managed_browser_returns_debugging_disabled_and_cleans_profile() {
        let root = std::env::temp_dir().join(format!("ewe-cdp-policy-{}", Ulid::new()));
        std::fs::create_dir_all(&root).unwrap();
        let script = make_fake_exec(
            &root,
            "managed-chrome",
            "#!/bin/sh\necho 'DevTools remote debugging is disallowed by the system admin.' >&2\nexit 1\n",
        );
        let mgr = Arc::new(CdpManager::new(Some(script), CdpTimeouts::default()));
        let err = mgr
            .open_isolated_page(
                FetchPolicy::loopback(8080, vec!["/__dev/".into()]),
                Viewport {
                    width: 400,
                    height: 300,
                    device_scale_factor: 1.0,
                },
            )
            .await
            .err()
            .expect("expected DebuggingDisabled error");
        assert!(matches!(err, CdpError::DebuggingDisabled(_)));
        assert_eq!(err.kind(), "unsupported");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn launch_timeout_reclaims_entire_process_group() {
        let root = std::env::temp_dir().join(format!("ewe-cdp-pgid-{}", Ulid::new()));
        std::fs::create_dir_all(&root).unwrap();
        let child_pid_file = root.join("sub.pid");
        let script = make_fake_exec(
            &root,
            "hang-chrome",
            &format!(
                "#!/bin/sh\nsleep 30 &\necho $! > {}\nwait\n",
                child_pid_file.display()
            ),
        );
        let timeouts = CdpTimeouts {
            launch: Duration::from_millis(350),
            ..CdpTimeouts::default()
        };
        let mgr = Arc::new(CdpManager::new(Some(script), timeouts));
        let err = mgr
            .open_isolated_page(
                FetchPolicy::loopback(8080, vec!["/__dev/".into()]),
                Viewport {
                    width: 400,
                    height: 300,
                    device_scale_factor: 1.0,
                },
            )
            .await
            .err()
            .expect("expected launch timeout");
        assert_eq!(err, CdpError::Timeout("launch"));

        // 确认子进程组内的孙进程也被一并 SIGKILL 回收
        if let Ok(pid_str) = std::fs::read_to_string(&child_pid_file)
            && let Ok(sub_pid) = pid_str.trim().parse::<i32>()
            && let Some(pid) = rustix::process::Pid::from_raw(sub_pid)
        {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let alive = rustix::process::test_kill_process(pid).is_ok();
            assert!(!alive, "descendant process {sub_pid} leaked after timeout");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_cdp_protocol_enforces_fetch_captures_diagnostics_and_screenshots() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/mock");

        let mut fake_png = Vec::new();
        fake_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        fake_png.extend_from_slice(&13u32.to_be_bytes());
        fake_png.extend_from_slice(b"IHDR");
        fake_png.extend_from_slice(&200u32.to_be_bytes());
        fake_png.extend_from_slice(&120u32.to_be_bytes());
        let fake_png_b64 = base64::engine::general_purpose::STANDARD.encode(&fake_png);

        let fetch_decisions = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let decisions_srv = fetch_decisions.clone();

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let req: Value = serde_json::from_str(&txt).unwrap();
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap();
                let sid = req["sessionId"].as_str().map(str::to_owned);
                match method {
                    "Target.createBrowserContext" => {
                        let _ = ws
                            .send(Message::Text(
                                json!({"id": id, "result": {"browserContextId": "ctx-1"}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                    "Target.createTarget" => {
                        let _ = ws
                            .send(Message::Text(
                                json!({"id": id, "result": {"targetId": "tgt-1"}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                    "Target.attachToTarget" => {
                        let _ = ws
                            .send(Message::Text(
                                json!({"id": id, "result": {"sessionId": "sess-1"}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                    "Page.navigate" => {
                        let _ = ws
                            .send(Message::Text(
                                json!({"id": id, "result": {"frameId": "f1"}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                        // 模拟一个放行请求、一个被阻断外网请求、一条运行异常与 loadEventFired
                        for ev in [
                            json!({
                                "sessionId": "sess-1",
                                "method": "Fetch.requestPaused",
                                "params": {
                                    "requestId": "req-ok",
                                    "request": {"url": "http://127.0.0.1:9000/__dev/preview.html"}
                                }
                            }),
                            json!({
                                "sessionId": "sess-1",
                                "method": "Fetch.requestPaused",
                                "params": {
                                    "requestId": "req-evil",
                                    "request": {"url": "https://evil.example/steal"}
                                }
                            }),
                            json!({
                                "sessionId": "sess-1",
                                "method": "Runtime.exceptionThrown",
                                "params": {
                                    "exceptionDetails": {
                                        "text": "Uncaught ReferenceError: boom",
                                        "url": "http://127.0.0.1:9000/__dev/preview.html",
                                        "lineNumber": 7,
                                        "columnNumber": 2
                                    }
                                }
                            }),
                            json!({
                                "sessionId": "sess-1",
                                "method": "Page.loadEventFired",
                                "params": {"timestamp": 1.0}
                            }),
                        ] {
                            let _ = ws.send(Message::Text(ev.to_string().into())).await;
                        }
                    }
                    "Fetch.continueRequest" | "Fetch.failRequest" => {
                        decisions_srv.lock().unwrap().push((
                            method.to_owned(),
                            req["params"]["requestId"].as_str().unwrap().to_owned(),
                        ));
                        let _ = ws
                            .send(Message::Text(
                                json!({"id": id, "sessionId": sid, "result": {}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                    "Page.captureScreenshot" => {
                        let _ = ws
                            .send(Message::Text(
                                json!({"id": id, "sessionId": sid, "result": {"data": fake_png_b64}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                    _ => {
                        let _ = ws
                            .send(Message::Text(
                                json!({"id": id, "sessionId": sid, "result": {}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                }
            }
        });

        let root = std::env::temp_dir().join(format!("ewe-cdp-mock-{}", Ulid::new()));
        std::fs::create_dir_all(&root).unwrap();
        let fake_browser = make_fake_exec(
            &root,
            "mock-chrome",
            &format!("#!/bin/sh\necho 'DevTools listening on {ws_url}' >&2\nsleep 30\n"),
        );
        let mgr = Arc::new(CdpManager::new(Some(fake_browser), CdpTimeouts::default()));
        let page = mgr
            .open_isolated_page(
                FetchPolicy::loopback(9000, vec!["/__dev/".into()]),
                Viewport {
                    width: 400,
                    height: 300,
                    device_scale_factor: 1.0,
                },
            )
            .await
            .unwrap();

        // 策略外 URL 在发送前即被拒绝
        assert!(matches!(
            page.navigate("https://evil.example/").await,
            Err(CdpError::UrlBlocked(_))
        ));

        page.navigate("http://127.0.0.1:9000/__dev/preview.html")
            .await
            .unwrap();

        let shot = page
            .capture_screenshot(ScreenshotClip {
                x: 0.0,
                y: 0.0,
                width: 200.0,
                height: 120.0,
                scale: 1.0,
            })
            .await
            .unwrap();
        assert_eq!((shot.width, shot.height), (200, 120));

        let diags = page.diagnostics();
        assert!(
            diags
                .iter()
                .any(|d| d.source == "fetch" && d.message.contains("evil.example"))
        );
        assert!(
            diags
                .iter()
                .any(|d| d.source == "runtime" && d.message.contains("boom"))
        );

        page.close().await.unwrap();
        mgr.shutdown().await;
        server_task.abort();

        let decisions = fetch_decisions.lock().unwrap().clone();
        assert!(decisions.contains(&("Fetch.continueRequest".into(), "req-ok".into())));
        assert!(decisions.contains(&("Fetch.failRequest".into(), "req-evil".into())));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn real_headless_browser_isolates_network_and_captures_clipped_png() {
        let Some(binary) = detect_browser() else {
            // 未安装本机 Chromium 且未设置 EWE_CHROMIUM 时跳过实机浏览器测试
            return;
        };

        // 启动一个极简 loopback HTTP 服务，页面发起一次外部请求并输出一条 console.error
        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_port = http_listener.local_addr().unwrap().port();
        let http_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut sock, _)) = http_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = "<!doctype html><html><body style='margin:0;background:#1e293b;color:#f8fafc'><div id='box' data-testid='session-count' style='width:240px;height:120px;background:#38bdf8'><span>会话 2</span></div><div data-testid='hidden-opacity' style='opacity:0'>隐藏</div><div data-testid='hidden-display' style='display:none'>不渲染</div><div data-testid='dup'>a</div><div data-testid='dup'>b</div><script>fetch('https://example.invalid/blocked').catch(()=>{});console.error('cdp-diag-sentinel');</script></body></html>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mgr = Arc::new(CdpManager::new(Some(binary), CdpTimeouts::default()));
        let page = mgr
            .open_isolated_page(
                FetchPolicy::loopback(http_port, vec!["/__dev/".into()]),
                Viewport {
                    width: 400,
                    height: 300,
                    device_scale_factor: 1.0,
                },
            )
            .await
            .unwrap();

        page.navigate(&format!("http://127.0.0.1:{http_port}/__dev/preview.html"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;

        let shot = page
            .capture_screenshot(ScreenshotClip {
                x: 0.0,
                y: 0.0,
                width: 240.0,
                height: 120.0,
                scale: 1.0,
            })
            .await
            .unwrap();
        assert_eq!((shot.width, shot.height), (240, 120));
        assert!(shot.png.len() > 100);

        // 验证只读 DOM/CSS 查询在真实 Chromium 中对可见、透明、不渲染、重复、缺失节点的判定
        let vis = page.query_test_id("session-count").await.unwrap();
        assert_eq!(vis.match_count, 1);
        assert_eq!(vis.text.as_deref(), Some("会话 2"));
        assert!(vis.visible);

        let hidden_op = page.query_test_id("hidden-opacity").await.unwrap();
        assert_eq!(hidden_op.match_count, 1);
        assert!(!hidden_op.visible);

        let hidden_disp = page.query_test_id("hidden-display").await.unwrap();
        assert_eq!(hidden_disp.match_count, 1);
        assert!(!hidden_disp.visible);

        let dup = page.query_test_id("dup").await.unwrap();
        assert_eq!(dup.match_count, 2);
        assert!(!dup.visible);

        let missing = page.query_test_id("does-not-exist").await.unwrap();
        assert_eq!(missing.match_count, 0);

        let diags = page.diagnostics();
        assert!(
            diags
                .iter()
                .any(|d| d.source == "fetch" && d.message.contains("example.invalid")),
            "expected blocked external fetch diagnostic, got {diags:?}"
        );
        assert!(
            diags
                .iter()
                .any(|d| d.source == "console" && d.message.contains("cdp-diag-sentinel")),
            "expected console error diagnostic, got {diags:?}"
        );

        page.close().await.unwrap();
        mgr.shutdown().await;
        http_task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn real_headless_browser_reclaims_timed_out_and_killed_zombies_and_recovers() {
        let Some(binary) = detect_browser() else {
            return;
        };

        // 1) 挂起 HTTP 服务：不回包以触发 navigate 超时并验证进程组回收
        let hang_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hang_port = hang_listener.local_addr().unwrap().port();
        let hang_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = hang_listener.accept().await {
                held.push(sock);
            }
        });

        // 2) 正常 HTTP 服务：用于验证超时/崩溃回收后 CdpManager 仍能恢复拉起新浏览器
        let ok_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_port = ok_listener.local_addr().unwrap().port();
        let ok_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut sock, _)) = ok_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = "<!doctype html><html><body><div data-testid='recovered' style='width:120px;height:40px'>RECOVERED</div></body></html>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let timeouts = CdpTimeouts {
            navigate: Duration::from_millis(450),
            ..CdpTimeouts::default()
        };
        let mgr = Arc::new(CdpManager::new(Some(binary), timeouts));
        let vp = Viewport {
            width: 320,
            height: 200,
            device_scale_factor: 1.0,
        };

        let page1 = mgr
            .open_isolated_page(FetchPolicy::loopback(hang_port, vec!["/__dev/".into()]), vp)
            .await
            .unwrap();
        let (pid1, dir1) = {
            let g = mgr.active_guard.lock().unwrap().clone().unwrap();
            let g = g.lock().unwrap();
            (g.pid.expect("chromium pid"), g.user_data_dir.clone())
        };
        let err = page1
            .navigate(&format!("http://127.0.0.1:{hang_port}/__dev/hang"))
            .await
            .unwrap_err();
        assert_eq!(err, CdpError::Timeout("navigate"));

        // 超时后浏览器已被 reset_browser 回收且临时 profile 目录已删除
        tokio::time::sleep(Duration::from_millis(80)).await;
        if let Some(pid) = rustix::process::Pid::from_raw(pid1 as i32) {
            assert!(
                rustix::process::test_kill_process(pid).is_err(),
                "timed-out Chromium pid {pid1} should be reaped, not left alive/zombie"
            );
        }
        assert!(!dir1.exists(), "profile dir {} should be removed", dir1.display());

        // 3) 恢复拉起新浏览器，再强杀模拟 Chromium 崩溃，验证下次调用再次干净回收并恢复
        let page2 = mgr
            .open_isolated_page(FetchPolicy::loopback(ok_port, vec!["/__dev/".into()]), vp)
            .await
            .unwrap();
        let (pid2, dir2) = {
            let g = mgr.active_guard.lock().unwrap().clone().unwrap();
            let g = g.lock().unwrap();
            (g.pid.expect("second chromium pid"), g.user_data_dir.clone())
        };
        assert_ne!(pid1, pid2);
        drop(page2);
        if let Some(pid) = rustix::process::Pid::from_raw(pid2 as i32) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
        tokio::time::sleep(Duration::from_millis(120)).await;

        let page3 = mgr
            .open_isolated_page(FetchPolicy::loopback(ok_port, vec!["/__dev/".into()]), vp)
            .await
            .unwrap();
        let (pid3, dir3) = {
            let g = mgr.active_guard.lock().unwrap().clone().unwrap();
            let g = g.lock().unwrap();
            (g.pid.expect("third chromium pid"), g.user_data_dir.clone())
        };
        assert_ne!(pid2, pid3);
        assert!(!dir2.exists(), "crashed Chromium profile dir should be cleaned");

        page3
            .navigate(&format!("http://127.0.0.1:{ok_port}/__dev/ok"))
            .await
            .unwrap();
        let obs = page3.query_test_id("recovered").await.unwrap();
        assert_eq!(obs.match_count, 1);
        assert_eq!(obs.text.as_deref(), Some("RECOVERED"));
        assert!(obs.visible);

        page3.close().await.unwrap();
        mgr.shutdown().await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        if let Some(pid) = rustix::process::Pid::from_raw(pid3 as i32) {
            assert!(
                rustix::process::test_kill_process(pid).is_err(),
                "final Chromium pid {pid3} should be reaped after shutdown"
            );
        }
        assert!(!dir3.exists(), "final profile dir should be cleaned");

        hang_task.abort();
        ok_task.abort();
    }

    #[test]
    fn append_bounded_utf8_truncates_multibyte_chars_at_char_boundary() {
        // 3 字节中文字符跨过 4096 字节上限时不得触发 UTF-8 切片 Panic
        let mut buf = "a".repeat(MAX_STDERR_BYTES - 2);
        append_bounded_utf8(&mut buf, "中文路径启动失败\n", MAX_STDERR_BYTES);
        assert_eq!(buf.len(), MAX_STDERR_BYTES - 2);

        let mut buf2 = "a".repeat(MAX_STDERR_BYTES - 4);
        append_bounded_utf8(&mut buf2, "中文路径启动失败\n", MAX_STDERR_BYTES);
        assert_eq!(buf2.len(), MAX_STDERR_BYTES - 1);
        assert!(buf2.ends_with('中'));

        // 4 字节 Emoji 跨边界同样安全截断
        let mut buf3 = String::new();
        append_bounded_utf8(&mut buf3, "ok🚀中文", 5);
        assert_eq!(buf3, "ok");
        append_bounded_utf8(&mut buf3, "🚀中文", 6);
        assert_eq!(buf3, "ok🚀");
    }
}
