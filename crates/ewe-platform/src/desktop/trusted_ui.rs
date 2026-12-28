//! 桌面端独立受信任审批与 D1 审阅弹窗子进程（`ewe _trusted-ui`）。
//!
//! 信任边界（见 `docs/designs/single_tree_extensions_design.md` §3.7）：
//! - `TrustedApprovalSnapshot` 与审批按钮绝不进入主窗口业务 QuickJS VM；
//! - 父进程仅在存在待审批项、活跃 Agent 授权提示或 D1 审阅窗时按需拉起 `ewe _trusted-ui`，
//!   无待处理项时发送 `Shutdown` 并回收子进程；
//! - 父子进程间仅通过私有 `stdin`/`stdout` JSON Lines 通信，父进程以请求 `code`、候选 `digest`
//!   与有效期复核并一次性消费决策；子进程异常退出、陈旧回复、摘要不匹配或超时均不批准；
//! - 子进程持续监听 `stdin` EOF，父进程异常退出时立即自毁，不留孤儿进程。

use crate::context::PlatformContext;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const PAIR_DECISION_TTL: Duration = Duration::from_secs(60);
const ACTIVATION_DECISION_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedPendingPair {
    pub code: String,
    pub view_id: String,
    pub block_id: String,
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedPendingActivation {
    pub code: String,
    pub mod_key: String,
    pub layout_name: String,
    #[serde(default)]
    pub digest: String,
    #[serde(default)]
    pub permission_version: String,
    pub declared_caps: String,
    pub runtime_data_scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedUntrustedProject {
    pub root: PathBuf,
    pub digest: String,
    pub summary_items: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedActiveAgentGrant {
    pub session_id: String,
    pub block_id: String,
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedApprovalSnapshot {
    pub pending_pair: Option<TrustedPendingPair>,
    pub pending_activation: Option<TrustedPendingActivation>,
    pub untrusted_projects: Vec<TrustedUntrustedProject>,
    #[serde(default)]
    pub active_agent_grants: Vec<TrustedActiveAgentGrant>,
}

impl TrustedApprovalSnapshot {
    pub fn is_empty(&self) -> bool {
        self.pending_pair.is_none()
            && self.pending_activation.is_none()
            && self.untrusted_projects.is_empty()
            && self.active_agent_grants.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewWindowSpec {
    pub preview_id: String,
    pub title: String,
    pub url: String,
}

/// 严格校验桌面 D1 预览审阅窗 URL：仅允许本机 loopback `/__dev/preview.html?ticket=<48位十六进制>`。
pub fn is_valid_loopback_preview_url(url: &str) -> bool {
    let rest = if let Some(rest) = url.strip_prefix("http://127.0.0.1:") {
        rest
    } else if let Some(rest) = url.strip_prefix("http://[::1]:") {
        rest
    } else {
        return false;
    };
    let Some((port_str, tail)) = rest.split_once("/__dev/preview.html?ticket=") else {
        return false;
    };
    let Ok(port) = port_str.parse::<u16>() else {
        return false;
    };
    port > 0
        && tail.len() == 48
        && tail
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TrustedUiCommand {
    Snapshot {
        snapshot: TrustedApprovalSnapshot,
    },
    ReviewWindow {
        review: Option<ReviewWindowSpec>,
    },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TrustedUiEvent {
    Ready {
        pid: u32,
    },
    PairDecision {
        code: String,
        allow: bool,
    },
    ActivationDecision {
        code: String,
        digest: String,
        allow: bool,
    },
    ProjectTrustDecision {
        root: PathBuf,
        digest: String,
        allow: bool,
    },
    RevokeAgentSession {
        session_id: String,
    },
    ReviewWindowClosed {
        preview_id: String,
    },
}

/// 从 `PlatformContext` 与 `SharedDevTools` 采集当前受信任审批快照（供父进程同步到 `_trusted-ui`）。
pub fn capture_trusted_approvals(
    ctx: &PlatformContext,
    devtools: Option<&ewe_devtools::SharedDevTools>,
) -> TrustedApprovalSnapshot {
    let mut snap = TrustedApprovalSnapshot::default();
    if let Some(dev) = devtools {
        let payload = dev.pending_approvals_for_host_shell();
        if let Some(p) = payload.get("pendingPair").filter(|v| v.is_object())
            && let Some(code) = p["code"].as_str()
        {
            snap.pending_pair = Some(TrustedPendingPair {
                code: code.to_string(),
                view_id: p["viewId"].as_str().unwrap_or_default().to_string(),
                block_id: p["blockId"].as_str().unwrap_or_default().to_string(),
                scope: p["scope"].as_str().unwrap_or_default().to_string(),
            });
        }
        if let Some(a) = payload.get("pendingActivation").filter(|v| v.is_object())
            && let Some(code) = a["code"].as_str()
        {
            snap.pending_activation = Some(TrustedPendingActivation {
                code: code.to_string(),
                mod_key: a["modKey"].as_str().unwrap_or_default().to_string(),
                layout_name: a["layoutName"].as_str().unwrap_or_default().to_string(),
                digest: a["digest"].as_str().unwrap_or_default().to_string(),
                permission_version: a["permissionVersion"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                declared_caps: serde_json::to_string(&a["declaredCaps"])
                    .unwrap_or_else(|_| "{}".to_string()),
                runtime_data_scope: a["runtimeDataScope"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            });
        }
        let agents = ctx.agents.lock().unwrap();
        for (session_id, grant) in agents.all_dev_session_contexts() {
            snap.active_agent_grants.push(TrustedActiveAgentGrant {
                session_id,
                block_id: grant.block_id.clone(),
                scope: grant.scope.clone(),
            });
        }
    }

    for proj in ctx.trust.lock().unwrap().pending_untrusted() {
        let mut items = proj.bot_files.clone();
        for m in &proj.mod_dirs {
            let caps = proj
                .mod_capabilities
                .get(m)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if caps.is_empty() {
                items.push(format!(".ewe/mods/{m}"));
            } else {
                items.push(format!(".ewe/mods/{m} [{}]", caps.join(", ")));
            }
        }
        snap.untrusted_projects.push(TrustedUntrustedProject {
            root: proj.root,
            digest: proj.digest,
            summary_items: items.join(", "),
        });
    }
    snap
}

/// 父进程侧决策复核器：按请求 `code`、候选 `digest` 与有效期一次性消费子进程回传的用户决策。
/// 陈旧回复、重复回放、摘要不匹配、超时或无对应活跃请求均被拒绝。
#[derive(Debug, Default)]
pub struct TrustedDecisionGuard {
    active_pair: Option<(String, Instant)>,
    active_activation: Option<(String, String, Instant)>,
    active_projects: Vec<(PathBuf, String)>,
    active_agent_sessions: Vec<String>,
    active_review_id: Option<String>,
    pair_ttl: Duration,
    activation_ttl: Duration,
}

impl TrustedDecisionGuard {
    pub fn new() -> Self {
        Self::with_ttls(PAIR_DECISION_TTL, ACTIVATION_DECISION_TTL)
    }

    pub fn with_ttls(pair_ttl: Duration, activation_ttl: Duration) -> Self {
        Self {
            active_pair: None,
            active_activation: None,
            active_projects: Vec::new(),
            active_agent_sessions: Vec::new(),
            active_review_id: None,
            pair_ttl,
            activation_ttl,
        }
    }

    pub fn sync_snapshot(
        &mut self,
        snap: &TrustedApprovalSnapshot,
        review: Option<&ReviewWindowSpec>,
        now: Instant,
    ) {
        match &snap.pending_pair {
            Some(pair) => {
                let keep = self
                    .active_pair
                    .as_ref()
                    .is_some_and(|(code, _)| code == &pair.code);
                if !keep {
                    self.active_pair = Some((pair.code.clone(), now));
                }
            }
            None => self.active_pair = None,
        }

        match &snap.pending_activation {
            Some(act) => {
                let keep = self
                    .active_activation
                    .as_ref()
                    .is_some_and(|(code, digest, _)| code == &act.code && digest == &act.digest);
                if !keep {
                    self.active_activation = Some((act.code.clone(), act.digest.clone(), now));
                }
            }
            None => self.active_activation = None,
        }

        self.active_projects = snap
            .untrusted_projects
            .iter()
            .map(|p| (p.root.clone(), p.digest.clone()))
            .collect();
        self.active_agent_sessions = snap
            .active_agent_grants
            .iter()
            .map(|g| g.session_id.clone())
            .collect();
        self.active_review_id = review.map(|r| r.preview_id.clone());
    }

    /// 校验并一次性消费来自 `_trusted-ui` 的用户决策事件。
    pub fn validate_and_consume(&mut self, event: &TrustedUiEvent, now: Instant) -> bool {
        match event {
            TrustedUiEvent::Ready { .. } => true,
            TrustedUiEvent::PairDecision { code, .. } => {
                let Some((expected, issued)) = &self.active_pair else {
                    return false;
                };
                if expected != code || now.saturating_duration_since(*issued) > self.pair_ttl {
                    return false;
                }
                self.active_pair = None;
                true
            }
            TrustedUiEvent::ActivationDecision {
                code,
                digest,
                allow,
            } => {
                let Some((expected_code, expected_digest, issued)) = &self.active_activation else {
                    return false;
                };
                if expected_code != code
                    || now.saturating_duration_since(*issued) > self.activation_ttl
                {
                    return false;
                }
                // 批准时必须严格匹配非空候选摘要；拒绝时仍校验 code 匹配。
                if *allow && (expected_digest.is_empty() || expected_digest != digest) {
                    return false;
                }
                if !expected_digest.is_empty() && expected_digest != digest {
                    return false;
                }
                self.active_activation = None;
                true
            }
            TrustedUiEvent::ProjectTrustDecision { root, digest, .. } => {
                let Some(pos) = self
                    .active_projects
                    .iter()
                    .position(|(r, d)| r == root && d == digest && !digest.is_empty())
                else {
                    return false;
                };
                self.active_projects.remove(pos);
                true
            }
            TrustedUiEvent::RevokeAgentSession { session_id } => {
                let Some(pos) = self
                    .active_agent_sessions
                    .iter()
                    .position(|s| s == session_id)
                else {
                    return false;
                };
                self.active_agent_sessions.remove(pos);
                true
            }
            TrustedUiEvent::ReviewWindowClosed { preview_id } => {
                if self.active_review_id.as_deref() != Some(preview_id.as_str()) {
                    return false;
                }
                self.active_review_id = None;
                true
            }
        }
    }
}

struct RunningChild {
    child: Child,
    stdin: ChildStdin,
    events: mpsc::Receiver<TrustedUiEvent>,
    _reader: std::thread::JoinHandle<()>,
}

/// 父进程侧按需调度器：按快照/审阅窗需求拉起 `ewe _trusted-ui`，空置后自动关闭回收。
pub struct TrustedUiSupervisor {
    exe: PathBuf,
    extra_args: Vec<String>,
    running: Option<RunningChild>,
    guard: TrustedDecisionGuard,
    last_snapshot: Option<TrustedApprovalSnapshot>,
    last_review: Option<ReviewWindowSpec>,
}

impl TrustedUiSupervisor {
    pub fn new(exe: PathBuf, extra_args: Vec<String>) -> Self {
        Self {
            exe,
            extra_args,
            running: None,
            guard: TrustedDecisionGuard::new(),
            last_snapshot: None,
            last_review: None,
        }
    }

    pub fn is_running(&mut self) -> bool {
        if let Some(running) = self.running.as_mut()
            && running.child.try_wait().ok().flatten().is_some()
        {
            self.running = None;
        }
        self.running.is_some()
    }

    pub fn child_pid(&mut self) -> Option<u32> {
        if self.is_running() {
            self.running.as_ref().map(|r| r.child.id())
        } else {
            None
        }
    }

    /// 同步最新审批快照与 D1 审阅窗状态：
    /// - 两者皆空时绝不拉起子进程，并主动回收已运行的子进程；
    /// - 非空时按需拉起并推送 JSON Lines 指令。
    pub fn sync(
        &mut self,
        snapshot: TrustedApprovalSnapshot,
        review: Option<ReviewWindowSpec>,
    ) -> Result<()> {
        let valid_review = review.filter(|r| is_valid_loopback_preview_url(&r.url));
        let now = Instant::now();
        self.guard
            .sync_snapshot(&snapshot, valid_review.as_ref(), now);

        if snapshot.is_empty() && valid_review.is_none() {
            self.last_snapshot = None;
            self.last_review = None;
            self.shutdown();
            return Ok(());
        }

        self.ensure_spawned()?;
        let snap_changed = self.last_snapshot.as_ref() != Some(&snapshot);
        let review_changed = self.last_review != valid_review;
        if snap_changed {
            self.send_command(&TrustedUiCommand::Snapshot {
                snapshot: snapshot.clone(),
            })?;
            self.last_snapshot = Some(snapshot);
        }
        if review_changed {
            self.send_command(&TrustedUiCommand::ReviewWindow {
                review: valid_review.clone(),
            })?;
            self.last_review = valid_review;
        }
        Ok(())
    }

    fn ensure_spawned(&mut self) -> Result<()> {
        if self.is_running() {
            return Ok(());
        }
        let mut cmd = Command::new(&self.exe);
        cmd.arg("_trusted-ui")
            .args(&self.extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd
            .spawn()
            .with_context(|| format!("启动 _trusted-ui 子进程失败: {}", self.exe.display()))?;
        let stdin = child.stdin.take().context("无法获取 _trusted-ui stdin")?;
        let stdout = child.stdout.take().context("无法获取 _trusted-ui stdout")?;
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::Builder::new()
            .name("ewe-trusted-ui-stdout".into())
            .spawn(move || {
                let buf = BufReader::new(stdout);
                for line in buf.lines() {
                    let Ok(line) = line else { break };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(event) = serde_json::from_str::<TrustedUiEvent>(trimmed)
                        && tx.send(event).is_err()
                    {
                        break;
                    }
                }
            })?;
        self.running = Some(RunningChild {
            child,
            stdin,
            events: rx,
            _reader: reader,
        });
        self.last_snapshot = None;
        self.last_review = None;
        Ok(())
    }

    fn send_command(&mut self, cmd: &TrustedUiCommand) -> Result<()> {
        let Some(running) = self.running.as_mut() else {
            anyhow::bail!("_trusted-ui 子进程未运行");
        };
        let mut line = serde_json::to_string(cmd)?;
        line.push('\n');
        running.stdin.write_all(line.as_bytes())?;
        running.stdin.flush()?;
        Ok(())
    }

    /// 读取并复核一条已通过 `TrustedDecisionGuard` 的事件（未通过复核的陈旧/非法事件会被静默丢弃）。
    pub fn try_recv_validated(&mut self) -> Option<TrustedUiEvent> {
        let now = Instant::now();
        let mut accepted = None;
        if let Some(running) = self.running.as_mut() {
            while let Ok(ev) = running.events.try_recv() {
                if self.guard.validate_and_consume(&ev, now) {
                    accepted = Some(ev);
                    break;
                }
                log::warn!("[trusted-ui] 拒绝过期或不匹配的审批回复: {ev:?}");
            }
        }
        accepted
    }

    pub fn recv_event_timeout(&mut self, timeout: Duration) -> Option<TrustedUiEvent> {
        let running = self.running.as_mut()?;
        running.events.recv_timeout(timeout).ok()
    }

    pub fn validate_event(&mut self, event: &TrustedUiEvent, now: Instant) -> bool {
        self.guard.validate_and_consume(event, now)
    }

    pub fn shutdown(&mut self) {
        let Some(mut running) = self.running.take() else {
            return;
        };
        let _ = writeln!(
            running.stdin,
            "{}",
            serde_json::to_string(&TrustedUiCommand::Shutdown).unwrap_or_default()
        );
        let _ = running.stdin.flush();
        drop(running.stdin);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if running.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = running.child.kill();
        let _ = running.child.wait();
    }
}

impl Drop for TrustedUiSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn emit_event(stdout: &Arc<Mutex<std::io::Stdout>>, event: &TrustedUiEvent) {
    if let Ok(line) = serde_json::to_string(event)
        && let Ok(mut out) = stdout.lock()
    {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

/// 隐藏子命令 `ewe _trusted-ui` 入口：
/// - 持续监听父进程 `stdin` 的 JSON Lines 命令；
/// - 收到 `Shutdown` 或 `stdin` EOF（父进程退出/崩溃）时立即退出，绝不残留孤儿进程；
/// - macOS / Windows 图形模式调用 `run_app(AppSource::Rust(...))` 渲染置顶审批窗与 D1 审阅弹窗；
/// - Linux 或 `--headless` 模式运行无头协议循环供自动化验证。
pub fn run_subprocess(args: &[String]) -> Result<()> {
    let headless = args.iter().any(|a| a == "--headless")
        || !cfg!(any(target_os = "macos", target_os = "windows"));
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    emit_event(
        &stdout,
        &TrustedUiEvent::Ready {
            pid: std::process::id(),
        },
    );

    if headless {
        let stdin = std::io::stdin();
        for line in BufReader::new(stdin.lock()).lines() {
            let Ok(line) = line else {
                // 父进程关闭管道 / 崩溃：立即退出防孤儿
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(cmd) = serde_json::from_str::<TrustedUiCommand>(trimmed) else {
                continue;
            };
            match cmd {
                TrustedUiCommand::Snapshot { .. } => {}
                TrustedUiCommand::ReviewWindow { review } => {
                    if let Some(ref spec) = review
                        && !is_valid_loopback_preview_url(&spec.url)
                    {
                        log::warn!("[trusted-ui] 拒绝非法审阅弹窗 URL: {}", spec.url);
                    }
                }
                TrustedUiCommand::Shutdown => break,
            }
        }
        return Ok(());
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        run_native_trusted_window(stdout)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Ok(())
    }
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows")),
    allow(dead_code)
)]
const TRUSTED_REFRESH_EVENT: &str = "ewe.trusted_ui.refresh";

#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows")),
    allow(dead_code)
)]
#[derive(Default)]
struct SharedUiState {
    snapshot: TrustedApprovalSnapshot,
    review: Option<ReviewWindowSpec>,
}

#[derive(Clone)]
struct TrustedUiRootProps {
    shared: Arc<Mutex<SharedUiState>>,
    stdout: Arc<Mutex<std::io::Stdout>>,
}

impl PartialEq for TrustedUiRootProps {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared) && Arc::ptr_eq(&self.stdout, &other.stdout)
    }
}

impl nsh_core::element::Props for TrustedUiRootProps {
    fn spec(_: &mut nsh_core::element::TsTypes) -> Vec<nsh_core::element::PropSpec> {
        Vec::new()
    }

    fn initial() -> Self {
        Self {
            shared: Arc::new(Mutex::new(SharedUiState::default())),
            stdout: Arc::new(Mutex::new(std::io::stdout())),
        }
    }

    fn set(
        &mut self,
        name: &str,
        _: Option<nsh_core::element::AnyValue>,
    ) -> std::result::Result<bool, nsh_core::element::PropError> {
        Err(nsh_core::element::PropError(format!(
            "unknown prop `{name}`"
        )))
    }

    fn set_slot(&mut self, _: &str, _: Option<nsh_core::element::Slot>) -> bool {
        false
    }

    fn set_children(&mut self, _: nsh_core::element::Children) -> bool {
        false
    }
}

fn approval_btn(label: &str, primary: bool, on_press: Box<dyn Fn()>) -> nsh_core::prelude::AnyElement {
    use nsh_core::prelude::*;

    let base = view()
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(7.0))
        .border_1()
        .on_press(move || on_press());
    if primary {
        base.bg(rgb(0xd97757))
            .border_color(rgb(0xd97757))
            .child(text(label.to_string()).text_size(px(12.0)).text_color(rgb(0xffffff)))
            .into_element()
    } else {
        base.bg(rgb(0x2a2a27))
            .border_color(rgb(0x3a3a36))
            .child(text(label.to_string()).text_size(px(12.0)).text_color(rgb(0xf0efec)))
            .into_element()
    }
}

struct TrustedUiRoot;

impl nsh_core::element::Component for TrustedUiRoot {
    type Props = TrustedUiRootProps;
    type Event = nsh_core::element::NoEvent;

    fn view(
        props: Self::Props,
        _cx: nsh_core::element::Scope<Self::Event>,
    ) -> impl nsh_core::prelude::IntoElement {
        use nsh_core::desktop::{WindowAttributes, WindowLevel};
        use nsh_core::element::desktop as nsh_desktop;
        use nsh_core::prelude::*;

        let version = signal(0u64);
        let review_open = signal(false);
        let review_title = signal(String::from("Isolated Extension Preview"));
        let review_url = signal(String::from("about:blank"));
        let review_id = signal(String::new());

        let shared_on_event = Arc::clone(&props.shared);
        on_host_event(TRUSTED_REFRESH_EVENT, move |_| {
            let guard = shared_on_event.lock().unwrap();
            if let Some(ref spec) = guard.review
                && is_valid_loopback_preview_url(&spec.url)
            {
                review_title.set(spec.title.clone());
                review_url.set(spec.url.clone());
                review_id.set(spec.preview_id.clone());
                review_open.set(true);
            } else {
                review_open.set(false);
                review_url.set("about:blank".into());
                review_id.set(String::new());
            }
            drop(guard);
            version.update(|v| *v += 1);
        });

        let shared_render = Arc::clone(&props.shared);
        let stdout_render = Arc::clone(&props.stdout);

        let mut approval_attrs = WindowAttributes::default();
        approval_attrs.level = Some(WindowLevel::Floating);
        approval_attrs.taskbar = Some(false);

        let approval_window = nsh_desktop::window()
            .id("trusted-approval")
            .title("ewe · Trusted Approval")
            .default_size(size(px(640.0), px(220.0)))
            .attributes(approval_attrs)
            .content(move || {
                let shared_body = Arc::clone(&shared_render);
                let stdout_body = Arc::clone(&stdout_render);
                view()
                    .size_full()
                    .bg(rgb(0x181816))
                    .p(px(14.0))
                    .flex_col()
                    .gap(px(10.0))
                    .child(dynamic(move || {
                        let _ = version.get();
                        let snap = shared_body.lock().unwrap().snapshot.clone();
                        let mut container = view().flex_col().gap(px(10.0));

                        if let Some(p) = snap.pending_pair {
                            let out_allow = Arc::clone(&stdout_body);
                            let code_allow = p.code.clone();
                            let out_deny = Arc::clone(&stdout_body);
                            let code_deny = p.code.clone();
                            container = container.child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.0))
                                    .child(
                                        text(format!(
                                            "DevTools 配对请求 ({})：目标 {} / {}，范围 {}",
                                            p.code, p.view_id, p.block_id, p.scope
                                        ))
                                        .text_size(px(12.0))
                                        .text_color(rgb(0xf0efec)),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .gap(px(6.0))
                                            .child(approval_btn(
                                                "允许",
                                                true,
                                                Box::new(move || {
                                                    emit_event(
                                                        &out_allow,
                                                        &TrustedUiEvent::PairDecision {
                                                            code: code_allow.clone(),
                                                            allow: true,
                                                        },
                                                    );
                                                }),
                                            ))
                                            .child(approval_btn(
                                                "拒绝",
                                                false,
                                                Box::new(move || {
                                                    emit_event(
                                                        &out_deny,
                                                        &TrustedUiEvent::PairDecision {
                                                            code: code_deny.clone(),
                                                            allow: false,
                                                        },
                                                    );
                                                }),
                                            )),
                                    ),
                            );
                        }

                        if let Some(a) = snap.pending_activation {
                            let out_allow = Arc::clone(&stdout_body);
                            let code_allow = a.code.clone();
                            let digest_allow = a.digest.clone();
                            let out_deny = Arc::clone(&stdout_body);
                            let code_deny = a.code.clone();
                            let digest_deny = a.digest.clone();
                            let perm_note = if a.permission_version.is_empty() {
                                format!("权限 {} · 数据范围：{}", a.declared_caps, a.runtime_data_scope)
                            } else {
                                format!(
                                    "权限模型 {}（可读取全部业务状态并调用业务 API）· 摘要 {}",
                                    a.permission_version,
                                    &a.digest[..a.digest.len().min(16)]
                                )
                            };
                            container = container.child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.0))
                                    .child(
                                        text(format!(
                                            "正式启用提案 ({})：扩展 {} → 布局 {} · {}",
                                            a.code, a.mod_key, a.layout_name, perm_note
                                        ))
                                        .text_size(px(12.0))
                                        .text_color(rgb(0xf0efec)),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .gap(px(6.0))
                                            .child(approval_btn(
                                                "确认启用",
                                                true,
                                                Box::new(move || {
                                                    emit_event(
                                                        &out_allow,
                                                        &TrustedUiEvent::ActivationDecision {
                                                            code: code_allow.clone(),
                                                            digest: digest_allow.clone(),
                                                            allow: true,
                                                        },
                                                    );
                                                }),
                                            ))
                                            .child(approval_btn(
                                                "拒绝",
                                                false,
                                                Box::new(move || {
                                                    emit_event(
                                                        &out_deny,
                                                        &TrustedUiEvent::ActivationDecision {
                                                            code: code_deny.clone(),
                                                            digest: digest_deny.clone(),
                                                            allow: false,
                                                        },
                                                    );
                                                }),
                                            )),
                                    ),
                            );
                        }

                        for proj in snap.untrusted_projects {
                            let out_allow = Arc::clone(&stdout_body);
                            let root_allow = proj.root.clone();
                            let digest_allow = proj.digest.clone();
                            container = container.child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.0))
                                    .child(
                                        text(format!(
                                            "未信任工作区扩展：{}（{} · 启用后可读取全部业务状态并调用业务 API）",
                                            proj.root.display(),
                                            proj.summary_items
                                        ))
                                        .text_size(px(12.0))
                                        .text_color(rgb(0xf0efec)),
                                    )
                                    .child(approval_btn(
                                        "信任并加载",
                                        true,
                                        Box::new(move || {
                                            emit_event(
                                                &out_allow,
                                                &TrustedUiEvent::ProjectTrustDecision {
                                                    root: root_allow.clone(),
                                                    digest: digest_allow.clone(),
                                                    allow: true,
                                                },
                                            );
                                        }),
                                    )),
                            );
                        }

                        for g in snap.active_agent_grants {
                            let out_revoke = Arc::clone(&stdout_body);
                            let sid = g.session_id.clone();
                            container = container.child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.0))
                                    .child(
                                        text(format!(
                                            "会话 {} 已授权 DevTools MCP（槽位 {} · 范围 {}）",
                                            g.session_id, g.block_id, g.scope
                                        ))
                                        .text_size(px(12.0))
                                        .text_color(rgb(0xf0efec)),
                                    )
                                    .child(approval_btn(
                                        "撤销会话授权",
                                        false,
                                        Box::new(move || {
                                            emit_event(
                                                &out_revoke,
                                                &TrustedUiEvent::RevokeAgentSession {
                                                    session_id: sid.clone(),
                                                },
                                            );
                                        }),
                                    )),
                            );
                        }

                        container.into_element()
                    }))
            });

        let stdout_close = Arc::clone(&props.stdout);
        let preview_window = nsh_desktop::window()
            .id("trusted-dev-preview")
            .title(review_title)
            .default_size(size(px(460.0), px(640.0)))
            .open(review_open)
            .on_open_change(move |ev| {
                review_open.set(ev.open);
                if !ev.open {
                    let pid = review_id.get();
                    if !pid.is_empty() {
                        emit_event(
                            &stdout_close,
                            &TrustedUiEvent::ReviewWindowClosed { preview_id: pid },
                        );
                    }
                }
            })
            .content(move || {
                view()
                    .size_full()
                    .flex_col()
                    .child(
                        view()
                            .h(px(28.0))
                            .px(px(10.0))
                            .items_center()
                            .bg(rgb(0x1e2028))
                            .child(
                                text("Isolated Extension Preview (Read-only Review · No Production Data)")
                                    .text_size(px(11.0))
                                    .text_color(rgb(0xc8cdd8)),
                            ),
                    )
                    .child(
                        view()
                            .flex_1()
                            .min_h(px(0.0))
                            .child(web_view(review_url).size_full()),
                    )
            });

        view()
            .child(approval_window)
            .child(preview_window)
            .into_element()
    }
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows")),
    allow(dead_code)
)]
fn build_trusted_ui_root(
    shared: Arc<Mutex<SharedUiState>>,
    stdout: Arc<Mutex<std::io::Stdout>>,
) -> nsh_core::element::Root {
    nsh_core::element::Root::new::<TrustedUiRoot>(move || TrustedUiRootProps {
        shared: Arc::clone(&shared),
        stdout: Arc::clone(&stdout),
    })
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn run_native_trusted_window(stdout: Arc<Mutex<std::io::Stdout>>) -> Result<()> {
    use anyhow::ensure;
    use nsh_engine::HostChannel;
    #[cfg(target_os = "macos")]
    use nsh_platform_macos as platform;
    #[cfg(target_os = "windows")]
    use nsh_platform_windows as platform;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[cfg(target_os = "macos")]
    {
        use nsh_platform_macos::objc2::MainThreadMarker;
        use nsh_platform_macos::objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
        if let Some(mtm) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        }
    }

    let shared = Arc::new(Mutex::new(SharedUiState::default()));
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let host = HostChannel::new();

    // 独立 stdin 读取线程：收到指令即刷新受信任 UI；stdin EOF 或 Shutdown 立即终止子进程防孤儿。
    {
        let shared = Arc::clone(&shared);
        let shutdown_flag = Arc::clone(&shutdown_flag);
        let host = host.clone();
        std::thread::Builder::new()
            .name("ewe-trusted-ui-stdin".into())
            .spawn(move || {
                let stdin = std::io::stdin();
                for line in BufReader::new(stdin.lock()).lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(cmd) = serde_json::from_str::<TrustedUiCommand>(trimmed) else {
                        continue;
                    };
                    match cmd {
                        TrustedUiCommand::Snapshot { snapshot } => {
                            shared.lock().unwrap().snapshot = snapshot;
                            let _ = host.send(TRUSTED_REFRESH_EVENT, serde_json::Value::Null);
                        }
                        TrustedUiCommand::ReviewWindow { review } => {
                            shared.lock().unwrap().review =
                                review.filter(|r| is_valid_loopback_preview_url(&r.url));
                            let _ = host.send(TRUSTED_REFRESH_EVENT, serde_json::Value::Null);
                        }
                        TrustedUiCommand::Shutdown => {
                            break;
                        }
                    }
                }
                shutdown_flag.store(true, Ordering::SeqCst);
                std::process::exit(0);
            })?;
    }

    let root = build_trusted_ui_root(Arc::clone(&shared), Arc::clone(&stdout));

    let options = platform::AppOptions {
        app_id: "dev.ewe.trusted-ui".to_string(),
        title: "ewe · Trusted Approval".to_string(),
        size: (640, 220),
        host,
        limits: platform::Limits::standalone(),
        ..Default::default()
    };
    let exit = platform::run_app(platform::AppSource::Rust(root), options);
    ensure!(
        shutdown_flag.load(Ordering::SeqCst) || exit == std::process::ExitCode::SUCCESS,
        "_trusted-ui 子进程异常退出"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_preview_url_validation_rejects_spoofing_and_accepts_valid_ticket() {
        let valid_ticket = "0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(is_valid_loopback_preview_url(&format!(
            "http://127.0.0.1:41234/__dev/preview.html?ticket={valid_ticket}"
        )));
        assert!(is_valid_loopback_preview_url(&format!(
            "http://[::1]:41234/__dev/preview.html?ticket={valid_ticket}"
        )));
        assert!(!is_valid_loopback_preview_url(&format!(
            "https://127.0.0.1:41234/__dev/preview.html?ticket={valid_ticket}"
        )));
        assert!(!is_valid_loopback_preview_url(&format!(
            "http://127.0.0.1:41234/__dev/preview.html?ticket={valid_ticket}&extra=1"
        )));
        assert!(!is_valid_loopback_preview_url(&format!(
            "http://evil.example:41234/__dev/preview.html?ticket={valid_ticket}"
        )));
        assert!(!is_valid_loopback_preview_url(
            "http://127.0.0.1:0/__dev/preview.html?ticket=0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_valid_loopback_preview_url(
            "http://127.0.0.1:41234/__dev/preview.html?ticket=short"
        ));
    }

    #[test]
    fn decision_guard_enforces_code_digest_ttl_and_one_shot_consumption() {
        let mut guard = TrustedDecisionGuard::with_ttls(
            Duration::from_secs(60),
            Duration::from_secs(120),
        );
        let t0 = Instant::now();
        let snap = TrustedApprovalSnapshot {
            pending_pair: Some(TrustedPendingPair {
                code: "PAIR-1".into(),
                view_id: "v1".into(),
                block_id: "workspace-side".into(),
                scope: "inspect,draft".into(),
            }),
            pending_activation: Some(TrustedPendingActivation {
                code: "ACT-1".into(),
                mod_key: "demo".into(),
                layout_name: "main-demo".into(),
                digest: "deadbeef1234".into(),
                permission_version: "ewe.extension.full-business.v1".into(),
                declared_caps: "{}".into(),
                runtime_data_scope: "full".into(),
            }),
            untrusted_projects: vec![TrustedUntrustedProject {
                root: PathBuf::from("/tmp/proj"),
                digest: "projdigest".into(),
                summary_items: ".ewe/extensions/foo".into(),
            }],
            active_agent_grants: vec![
                TrustedActiveAgentGrant {
                    session_id: "conv-1".into(),
                    block_id: "workspace-side".into(),
                    scope: "inspect".into(),
                },
                TrustedActiveAgentGrant {
                    session_id: "conv-ewe-bg".into(),
                    block_id: "pane-chat".into(),
                    scope: "inspect,draft".into(),
                },
            ],
        };
        guard.sync_snapshot(&snap, None, t0);

        // Mismatched digest or wrong code MUST be rejected
        assert!(!guard.validate_and_consume(
            &TrustedUiEvent::ActivationDecision {
                code: "ACT-1".into(),
                digest: "wrong-digest".into(),
                allow: true,
            },
            t0 + Duration::from_secs(5),
        ));
        assert!(!guard.validate_and_consume(
            &TrustedUiEvent::ActivationDecision {
                code: "ACT-WRONG".into(),
                digest: "deadbeef1234".into(),
                allow: true,
            },
            t0 + Duration::from_secs(5),
        ));

        // Expired decision MUST be rejected
        assert!(!guard.validate_and_consume(
            &TrustedUiEvent::ActivationDecision {
                code: "ACT-1".into(),
                digest: "deadbeef1234".into(),
                allow: true,
            },
            t0 + Duration::from_secs(121),
        ));

        // Valid activation succeeds once, then replay is rejected
        assert!(guard.validate_and_consume(
            &TrustedUiEvent::ActivationDecision {
                code: "ACT-1".into(),
                digest: "deadbeef1234".into(),
                allow: true,
            },
            t0 + Duration::from_secs(10),
        ));
        assert!(!guard.validate_and_consume(
            &TrustedUiEvent::ActivationDecision {
                code: "ACT-1".into(),
                digest: "deadbeef1234".into(),
                allow: true,
            },
            t0 + Duration::from_secs(11),
        ));

        // Pair one-shot & TTL
        assert!(!guard.validate_and_consume(
            &TrustedUiEvent::PairDecision {
                code: "PAIR-1".into(),
                allow: true,
            },
            t0 + Duration::from_secs(61),
        ));
        assert!(guard.validate_and_consume(
            &TrustedUiEvent::PairDecision {
                code: "PAIR-1".into(),
                allow: true,
            },
            t0 + Duration::from_secs(10),
        ));
        assert!(!guard.validate_and_consume(
            &TrustedUiEvent::PairDecision {
                code: "PAIR-1".into(),
                allow: true,
            },
            t0 + Duration::from_secs(11),
        ));

        // Project trust one-shot
        assert!(!guard.validate_and_consume(
            &TrustedUiEvent::ProjectTrustDecision {
                root: PathBuf::from("/tmp/proj"),
                digest: "bad".into(),
                allow: true,
            },
            t0,
        ));
        assert!(guard.validate_and_consume(
            &TrustedUiEvent::ProjectTrustDecision {
                root: PathBuf::from("/tmp/proj"),
                digest: "projdigest".into(),
                allow: true,
            },
            t0,
        ));
        assert!(!guard.validate_and_consume(
            &TrustedUiEvent::ProjectTrustDecision {
                root: PathBuf::from("/tmp/proj"),
                digest: "projdigest".into(),
                allow: true,
            },
            t0,
        ));
    }

    #[test]
    fn trusted_ui_root_mounts_and_refreshes_in_nsh_engine() {
        use nsh_core::{MountBatch, MountItem, Points, Size};
        use nsh_engine::{App, Engine, EngineConfig, HostChannel, MountSink};

        struct TestSink {
            items: mpsc::Sender<MountItem>,
            errors: mpsc::Sender<String>,
        }
        impl MountSink for TestSink {
            fn submit(&self, batch: MountBatch) {
                for item in batch.items {
                    let _ = self.items.send(item);
                }
            }
            fn report_error(&self, error: &str) {
                let _ = self.errors.send(error.to_string());
            }
        }

        let shared = Arc::new(Mutex::new(SharedUiState {
            snapshot: TrustedApprovalSnapshot {
                pending_pair: Some(TrustedPendingPair {
                    code: "PAIR-TEST".into(),
                    view_id: "view-1".into(),
                    block_id: "chat".into(),
                    scope: "read".into(),
                }),
                ..Default::default()
            },
            review: None,
        }));
        let stdout = Arc::new(Mutex::new(std::io::stdout()));
        let host = HostChannel::new();
        let root = build_trusted_ui_root(Arc::clone(&shared), stdout);

        let (item_tx, item_rx) = mpsc::channel();
        let (err_tx, err_rx) = mpsc::channel();
        let mut config = EngineConfig::new(App::Rust(root));
        config.host = host.clone();
        config.viewport = Size::new(Points(640.0), Points(220.0));
        let _engine = Engine::start(
            config,
            || nsh_core::ApproxTextEngine,
            TestSink {
                items: item_tx,
                errors: err_tx,
            },
        )
        .expect("trusted ui engine should start");

        let _ = host.send(TRUSTED_REFRESH_EVENT, serde_json::Value::Null);

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_pair_prompt = false;
        while Instant::now() < deadline {
            match item_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(MountItem::Text { text, .. }) if text.text.contains("PAIR-TEST") => {
                    saw_pair_prompt = true;
                    break;
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(
            err_rx.try_recv().is_err(),
            "trusted ui root should mount without engine errors"
        );
        assert!(
            saw_pair_prompt,
            "trusted ui root should render pending pair prompt"
        );
    }
}
