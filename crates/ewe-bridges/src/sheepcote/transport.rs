//! Sheepcote 传输、独立 Worker 守护进程与本机引导工具：
//! - 持久化全局唯一 `machine_id`（`<state_dir>/machine_id`，其中 `state_dir` 为 `<ewe_state_dir>/sheepcote`）
//! - `WorkerLockGuard` 排他锁（防止同目录双开 Worker 互踢 `holder.sock` / Cloud `machine_id`）
//! - `ewe --internal-holder` 与 `ewe --internal-worker` detached 拉起器（保证误关窗口时 PTY / Agent / Exec 不中断）
//! - `LocalIpc` Plain NDJSON `system.hello` → 9 字节 Framed 二进制流无损升级客户端
//! - Cloud WebSocket 直连客户端（复用 `sheepcote-transport` 的 `websocket-client`）与凭据读写

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use bytes::BytesMut;
use serde::{Deserialize, Serialize};
use sheepcote_core::config::WorkerConfig;
use sheepcote_core::local_ipc::{
    LocalEndpointKind, LocalIpcStream, PrefixedStream, resolve_runtime_dir,
};
use sheepcote_core::ports::{ConfigReloader, SessionTransport, TransportDialer, TransportKind};
use sheepcote_proto::methods::{FeatureFlag, HelloParams, HelloResult};
use sheepcote_proto::rpc::{RpcId, RpcMessage, RpcRequest};
use sheepcote_runtime::{HolderSpawner, WorkerRuntime};
use sheepcote_transport::{
    DefaultTransportDialer, FramedStreamTransport, NodeTokenFile, serve_local_ipc,
};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 供 `ewe` UI 连接 Cloud `/v1/websocket` 的客户端凭据（`role = "member"` 或复合角色）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientTokenFile {
    #[serde(alias = "hub_url")]
    pub cloud_url: String,
    #[serde(default)]
    pub principal_id: Option<String>,
    #[serde(default)]
    pub bearer_token: Option<String>,
    #[serde(default, alias = "hub_tls_fingerprint")]
    pub cloud_tls_fingerprint: Option<String>,
}

/// 独立 Worker 进程排他文件锁（`<runtime_dir>/worker.lock`）。
pub struct WorkerLockGuard {
    _file: File,
    path: PathBuf,
}

impl WorkerLockGuard {
    pub fn try_acquire(state_dir: &Path) -> Result<Option<Self>> {
        let runtime_dir = resolve_runtime_dir(state_dir);
        std::fs::create_dir_all(&runtime_dir)
            .with_context(|| format!("创建 sheepcote runtime 目录失败: {}", runtime_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700));
        }
        let lock_path = runtime_dir.join("worker.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("打开 worker.lock 失败: {}", lock_path.display()))?;

        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                _file: file,
                path: lock_path,
            })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(err) => Err(anyhow!("获取 worker.lock 失败: {err}")),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// 读取或首次生成并持久化本机唯一 `machine_id`（`<state_dir>/machine_id`）。
pub fn load_or_create_machine_id(state_dir: &Path) -> Result<String> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("创建 sheepcote 状态目录失败: {}", state_dir.display()))?;
    let path = state_dir.join("machine_id");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let id = format!("m_{}", ulid::Ulid::new());
    std::fs::write(&path, format!("{id}\n"))
        .with_context(|| format!("写入持久化 machine_id 失败: {}", path.display()))?;
    Ok(id)
}

/// 读取独立 Worker 的 Cloud 反向隧道凭据（`<state_dir>/node_token.json`）。
pub fn load_node_token(state_dir: &Path) -> Option<NodeTokenFile> {
    let raw = std::fs::read_to_string(state_dir.join("node_token.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

/// 读取 `ewe` UI 客户端的 Cloud 凭据：优先 `client_token.json`，其次兼容单凭据 `node_token.json`。
pub fn load_client_token(state_dir: &Path) -> Option<ClientTokenFile> {
    if let Ok(raw) = std::fs::read_to_string(state_dir.join("client_token.json")) {
        if let Ok(tok) = serde_json::from_str::<ClientTokenFile>(&raw) {
            return Some(tok);
        }
    }
    load_node_token(state_dir).map(|n| ClientTokenFile {
        cloud_url: n.cloud_url,
        principal_id: Some(n.principal_id),
        bearer_token: n.bearer_token,
        cloud_tls_fingerprint: n.cloud_tls_fingerprint,
    })
}

/// 探测本机常见交互式 Shell 作为 `WorkerConfig.allowed_exec_prefixes` 的默认白名单，
/// 确保 `terminal.run` 开箱可用，同时不放开任意未授权命令执行。
pub fn default_shell_exec_prefixes() -> Vec<Vec<String>> {
    let mut entries: Vec<String> = Vec::new();
    let mut push_unique = |val: String| {
        let trimmed = val.trim();
        if !trimmed.is_empty() && !entries.iter().any(|e| e == trimmed) {
            entries.push(trimmed.to_string());
        }
    };

    #[cfg(unix)]
    {
        if let Ok(shell) = std::env::var("SHELL") {
            let trimmed = shell.trim().to_string();
            if !trimmed.is_empty() {
                push_unique(trimmed.clone());
                if let Some(base) = Path::new(&trimmed).file_name().and_then(|n| n.to_str()) {
                    push_unique(base.to_string());
                }
            }
        }
        for candidate in [
            "/bin/zsh",
            "/usr/bin/zsh",
            "/bin/bash",
            "/usr/bin/bash",
            "/bin/sh",
            "/usr/bin/sh",
            "/usr/bin/env",
        ] {
            if Path::new(candidate).exists() {
                push_unique(candidate.to_string());
            }
        }
        for bare in ["zsh", "bash", "sh", "fish"] {
            push_unique(bare.to_string());
        }
    }

    #[cfg(windows)]
    {
        for bare in ["pwsh", "pwsh.exe", "powershell", "powershell.exe", "cmd", "cmd.exe"] {
            push_unique(bare.to_string());
        }
    }

    entries.into_iter().map(|p| vec![p]).collect()
}

/// 构造独立 Worker 的运行时配置：
/// 1. 若存在 `<state_dir>/worker.toml`（或指定 `config_path`），从中加载 `[worker]`；
/// 2. 确保 `state_dir`、`machine_allowed_roots` 与 `allowed_exec_prefixes` 均有可用默认值。
pub fn load_or_default_worker_config(
    state_dir: &Path,
    config_path: Option<&Path>,
) -> Result<WorkerConfig> {
    let candidate = config_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state_dir.join("worker.toml"));
    let mut cfg = if candidate.is_file() {
        let raw = std::fs::read_to_string(&candidate)
            .with_context(|| format!("读取 Worker 配置失败: {}", candidate.display()))?;
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            worker: Option<WorkerConfig>,
        }
        if let Ok(wrapped) = toml::from_str::<Wrapper>(&raw) {
            if let Some(w) = wrapped.worker {
                w
            } else {
                toml::from_str::<WorkerConfig>(&raw)?
            }
        } else {
            toml::from_str::<WorkerConfig>(&raw)?
        }
    } else {
        WorkerConfig::default()
    };

    cfg.state_dir = state_dir.to_path_buf();

    if cfg.machine_allowed_roots.is_empty() {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            cfg.machine_allowed_roots.push(home.into());
        } else if let Ok(cwd) = std::env::current_dir() {
            cfg.machine_allowed_roots.push(cwd);
        }
    }

    if cfg.allowed_exec_prefixes.is_empty() {
        cfg.allowed_exec_prefixes = default_shell_exec_prefixes();
    }

    Ok(cfg)
}

/// 内部子进程随父进程退出的命令行标记（非 release 调试模式默认启用）。
pub const EXIT_WITH_PARENT_FLAG: &str = "--exit-with-parent";

/// 非 release（debug/dev）构建下，本地拉起的 Sheepcote Worker 应随 `ewe` 窗口/进程一起销毁，便于调试；
/// release 构建下保持 detached 独立守护模式，误关窗口不中断终端 PTY / Agent / Cloud 隧道。
pub const fn is_worker_scoped_to_parent() -> bool {
    cfg!(debug_assertions)
}

/// 由当前宿主进程托管的内部子进程句柄（非 release 调试模式下用于随宿主窗口/进程一起销毁）。
///
/// 通过保持子进程 `stdin` 管道写端打开实现跨平台（macOS / Linux / Windows）父进程退出感知：
/// - 正常退出：`terminate()` 主动关闭 `stdin` 触发子进程优雅关闭，短暂等待后兜底 `kill` + `wait`；
/// - 异常退出 / `SIGKILL` / 崩溃：OS 内核自动关闭管道写端，子进程读到 EOF 后自动优雅退出。
pub struct OwnedChildProcess {
    child: Option<std::process::Child>,
    label: &'static str,
}

impl OwnedChildProcess {
    pub fn new(child: std::process::Child, label: &'static str) -> Self {
        Self {
            child: Some(child),
            label,
        }
    }

    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().map(std::process::Child::id)
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => child.try_wait(),
            None => Ok(None),
        }
    }

    /// 优雅关闭并回收子进程：
    /// 1. 关闭 `stdin` 管道写端，通知 `--exit-with-parent` 子进程优雅退出；
    /// 2. 最多等待 1.5s 完成锁/Socket 清理；
    /// 3. 超时仍未退出则强制 `kill()` + `wait()` 回收。
    pub fn terminate(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let pid = child.id();
        drop(child.stdin.take());

        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    log::info!(
                        "[{}] 托管子进程已随宿主退出 (pid={}, status={})",
                        self.label,
                        pid,
                        status
                    );
                    return;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => {
                    log::warn!(
                        "[{}] 查询托管子进程状态失败 (pid={}): {err}",
                        self.label,
                        pid
                    );
                    break;
                }
            }
        }

        log::warn!(
            "[{}] 托管子进程优雅退出超时，执行强制终止 (pid={})",
            self.label,
            pid
        );
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for OwnedChildProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// 构造拉起 `ewe --internal-holder --state-dir <dir>` 的 detached `HolderSpawner`。
pub fn make_internal_holder_spawner() -> HolderSpawner {
    Arc::new(|state_dir: &Path| {
        spawn_detached_self(&[
            "--internal-holder".into(),
            "--state-dir".into(),
            state_dir.to_string_lossy().into_owned(),
        ])
    })
}

fn make_scoped_holder_spawner(
    owned_holders: Arc<std::sync::Mutex<Vec<OwnedChildProcess>>>,
) -> HolderSpawner {
    Arc::new(move |state_dir: &Path| {
        let child = spawn_scoped_self(
            &[
                "--internal-holder".into(),
                "--state-dir".into(),
                state_dir.to_string_lossy().into_owned(),
                EXIT_WITH_PARENT_FLAG.into(),
            ],
            "internal-holder",
        )?;
        log::info!(
            "[internal-worker] 非 release/托管模式：已拉起随 Worker 销毁的 PTY holder (pid={:?}, state_dir={})",
            child.id(),
            state_dir.display()
        );
        owned_holders.lock().unwrap().push(child);
        Ok(())
    })
}

/// 以 detached 方式拉起 `ewe --internal-worker --state-dir <dir>` 独立守护进程（release 模式）。
pub fn spawn_detached_worker(state_dir: &Path) -> Result<()> {
    spawn_detached_self(&[
        "--internal-worker".into(),
        "--state-dir".into(),
        state_dir.to_string_lossy().into_owned(),
    ])
}

/// 以父进程托管方式拉起 `ewe --internal-worker --state-dir <dir> --exit-with-parent`（非 release 调试模式）。
pub fn spawn_scoped_worker(state_dir: &Path) -> Result<OwnedChildProcess> {
    spawn_scoped_self(
        &[
            "--internal-worker".into(),
            "--state-dir".into(),
            state_dir.to_string_lossy().into_owned(),
            EXIT_WITH_PARENT_FLAG.into(),
        ],
        "internal-worker",
    )
}

/// 按当前构建模式拉起本机 Sheepcote Worker：
/// - 非 release 模式（`cfg!(debug_assertions)`）：随当前 `ewe` 窗口/进程一起销毁，返回托管句柄；
/// - release 模式：以 detached 独立守护进程方式拉起，返回 `Ok(None)`。
pub fn spawn_worker_for_current_profile(state_dir: &Path) -> Result<Option<OwnedChildProcess>> {
    if is_worker_scoped_to_parent() {
        let child = spawn_scoped_worker(state_dir)?;
        log::info!(
            "[sheepcote] 非 release 模式：已拉起随宿主进程销毁的本地 Worker (pid={:?}, state_dir={})",
            child.id(),
            state_dir.display()
        );
        Ok(Some(child))
    } else {
        spawn_detached_worker(state_dir)?;
        Ok(None)
    }
}

fn spawn_scoped_self(args: &[String], label: &'static str) -> Result<OwnedChildProcess> {
    let exe = std::env::current_exe().context("无法定位当前 ewe 可执行文件")?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let child = cmd.spawn().with_context(|| {
        format!(
            "拉起托管子进程失败: {} {:?}",
            exe.display(),
            args
        )
    })?;
    Ok(OwnedChildProcess::new(child, label))
}

fn spawn_detached_self(args: &[String]) -> Result<()> {
    let exe = std::env::current_exe().context("无法定位当前 ewe 可执行文件")?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid()` is async-signal-safe and detaches child into its own session.
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc_setsid();
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    cmd.spawn().with_context(|| {
        format!(
            "拉起 detached 子进程失败: {} {:?}",
            exe.display(),
            args
        )
    })?;
    Ok(())
}

#[cfg(unix)]
unsafe fn libc_setsid() -> i32 {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe { setsid() }
}

struct InternalWorkerReloader {
    state_dir: PathBuf,
    config_path: Option<PathBuf>,
    worker: Arc<WorkerRuntime>,
    last_cloud_sig: std::sync::Mutex<Option<String>>,
}

impl InternalWorkerReloader {
    fn current_token_sig(state_dir: &Path) -> Option<String> {
        let tok = load_node_token(state_dir)?;
        Some(format!(
            "{}|{}|{}|{}",
            tok.cloud_url,
            tok.machine_id,
            tok.principal_id,
            tok.bearer_token.as_deref().unwrap_or("")
        ))
    }
}

#[async_trait]
impl ConfigReloader for InternalWorkerReloader {
    async fn reload_from_disk(&self) -> Result<Vec<String>> {
        let new_cfg = load_or_default_worker_config(&self.state_dir, self.config_path.as_deref())?;
        let mut applied = self.worker.apply_reloaded_config(new_cfg)?;

        let next_sig = Self::current_token_sig(&self.state_dir);
        let mut prev_guard = self.last_cloud_sig.lock().unwrap();
        if *prev_guard != next_sig {
            *prev_guard = next_sig.clone();
            drop(prev_guard);
            if next_sig.is_some() {
                let dialer: Arc<dyn TransportDialer> = Arc::new(DefaultTransportDialer);
                self.worker.connect_cloud(dialer);
                applied.push("worker.cloud_uplink:connected".into());
            } else {
                self.worker.disconnect_cloud();
                applied.push("worker.cloud_uplink:disconnected".into());
            }
        }
        Ok(applied)
    }
}

/// 独立运行的 `ewe --internal-worker` 守护进程主循环：
/// - 持有 `<runtime_dir>/worker.lock` 排他锁（已存在则直接返回 `Ok(())`）
/// - 托管 `WorkerRuntime`（PTY 经 detached `holder` 保活、ACP Agent 池、`LocalEventRing`）
/// - 通过 `LocalIpc` 提供无入站端口的 OpenRPC + Framed 二进制多路复用服务
/// - 检测到 `node_token.json` 时自动拉起 Cloud 反向隧道，并支持通过 `system.reload` 热切换
pub async fn run_internal_worker(
    state_dir: &Path,
    config_path: Option<&Path>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    run_internal_worker_with_options(state_dir, config_path, false, shutdown_rx).await
}

/// 同 `run_internal_worker`，当 `exit_with_parent = true`（非 release 调试模式）时，
/// 同步托管由本 Worker 拉起的 `--internal-holder`，并在 Worker 退出时一并销毁。
pub async fn run_internal_worker_with_options(
    state_dir: &Path,
    config_path: Option<&Path>,
    exit_with_parent: bool,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    if *shutdown_rx.borrow() {
        return Ok(());
    }

    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("创建 sheepcote state 目录失败: {}", state_dir.display()))?;

    let Some(_lock) = WorkerLockGuard::try_acquire(state_dir)? else {
        log::info!(
            "[internal-worker] {} 已有独立 Worker 实例在运行，直接退出",
            state_dir.display()
        );
        return Ok(());
    };

    let node_tok = load_node_token(state_dir);
    let machine_id = match node_tok.as_ref().map(|t| t.machine_id.trim()) {
        Some(mid) if !mid.is_empty() => mid.to_string(),
        _ => load_or_create_machine_id(state_dir)?,
    };

    let owned_holders = if exit_with_parent {
        Some(Arc::new(std::sync::Mutex::new(Vec::<OwnedChildProcess>::new())))
    } else {
        None
    };
    let holder_spawner = match &owned_holders {
        Some(holders) => make_scoped_holder_spawner(Arc::clone(holders)),
        None => make_internal_holder_spawner(),
    };

    let worker_cfg = load_or_default_worker_config(state_dir, config_path)?;
    let worker = WorkerRuntime::new(
        machine_id.clone(),
        worker_cfg,
        None,
        Some(holder_spawner),
    )?;

    let initial_sig = InternalWorkerReloader::current_token_sig(state_dir);
    let reloader = Arc::new(InternalWorkerReloader {
        state_dir: state_dir.to_path_buf(),
        config_path: config_path.map(Path::to_path_buf),
        worker: Arc::clone(&worker),
        last_cloud_sig: std::sync::Mutex::new(initial_sig.clone()),
    });
    worker.set_reloader(reloader);

    // 接回上次存活的 holder PTY，并在后台触发 ACP Agent 自动扫描
    let _ = worker.terminals.reconcile_existing_holder().await;
    worker.harness.spawn_background_discovery();

    if initial_sig.is_some() {
        let dialer: Arc<dyn TransportDialer> = Arc::new(DefaultTransportDialer);
        worker.connect_cloud(dialer);
    }

    if *shutdown_rx.borrow() {
        log::info!("[internal-worker] 启动完成前已收到关闭信号，直接退出");
        worker.shutdown();
        if let Some(holders) = owned_holders {
            holders.lock().unwrap().clear();
        }
        return Ok(());
    }

    log::info!(
        "[internal-worker] Sheepcote Worker 已启动 (machine_id={}, state_dir={}, exit_with_parent={})",
        machine_id,
        state_dir.display(),
        exit_with_parent
    );

    let dispatcher: Arc<dyn sheepcote_core::ports::RpcDispatcher> = worker.clone();
    let acceptor: Arc<dyn sheepcote_core::ports::SessionAcceptor> = worker.clone();
    let ipc_res = serve_local_ipc(state_dir, dispatcher, acceptor, shutdown_rx).await;

    // 优雅退出：release 模式下 detached holder 中的 PTY 继续保活；非 release 托管模式下连同 holder 一并清理
    worker.shutdown();
    if let Some(holders) = owned_holders {
        holders.lock().unwrap().clear();
    }
    ipc_res
}

/// 连接本机 `LocalIpc` 端点并完成 Plain NDJSON `system.hello { framed: true }` → Framed 二进制流无损升级。
pub async fn connect_local_ipc_framed(
    state_dir: &Path,
    client_name: &str,
) -> Result<(Box<dyn SessionTransport>, HelloResult)> {
    let mut stream = LocalIpcStream::connect(state_dir, LocalEndpointKind::Rpc)
        .await
        .with_context(|| format!("连接本机 LocalIpc 失败: {}", state_dir.display()))?;

    let hello_params = HelloParams {
        client_name: Some(client_name.to_string()),
        protocol_generation: Some(1),
        features: vec![
            FeatureFlag::FramedBinary,
            FeatureFlag::AutomaticInput,
            FeatureFlag::ResizeNotifications,
            FeatureFlag::LongPoll,
            FeatureFlag::ExecStderrFrame,
        ],
        ..HelloParams::default()
    };
    let req = RpcRequest::new(
        RpcId::String("hello-upgrade".into()),
        "system.hello",
        serde_json::to_value(hello_params)?,
    );
    let mut out = serde_json::to_vec(&req)?;
    out.push(b'\n');
    stream.write_all(&out).await?;
    stream.flush().await?;

    // 按字节读到首个 `\n`，把后续可能紧跟的 Framed 字节无损保留在 `BytesMut` 中
    let mut buf = BytesMut::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let resp_line = loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            break buf.split_to(pos + 1);
        }
        if buf.len() > sheepcote_proto::frame::MAX_CH0_FRAME_LEN {
            bail!("LocalIpc system.hello 响应超限");
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            bail!("LocalIpc 在 system.hello 完成前关闭");
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let msg = RpcMessage::parse_slice(resp_line.as_ref().trim_ascii())
        .map_err(|e| anyhow!("解析 LocalIpc system.hello 响应失败: {e}"))?;
    let resp = match msg {
        RpcMessage::Response(r) => r,
        _ => bail!("LocalIpc system.hello 收到非 Response 报文"),
    };
    if let Some(err) = resp.error {
        bail!("LocalIpc system.hello 失败: {} ({})", err.message, err.code);
    }
    let val = resp.result.context("LocalIpc system.hello 返回空 result")?;
    let hello: HelloResult = serde_json::from_value(val).context("解析 HelloResult 失败")?;

    let prefixed = PrefixedStream::new(buf, stream);
    let transport: Box<dyn SessionTransport> = Box::new(FramedStreamTransport::new(
        TransportKind::LocalIpc,
        prefixed,
    ));
    Ok((transport, hello))
}

/// 附着本机已运行的独立 Worker（兼容外部 `sheepcote core`）；若未运行则按 `spawner` 拉起后轮询就绪。
pub async fn ensure_local_worker_connected<F>(
    state_dir: &Path,
    client_name: &str,
    spawner: F,
) -> Result<(
    Box<dyn SessionTransport>,
    HelloResult,
    Option<OwnedChildProcess>,
)>
where
    F: FnOnce(&Path) -> Result<Option<OwnedChildProcess>>,
{
    if let Ok((transport, hello)) = connect_local_ipc_framed(state_dir, client_name).await {
        return Ok((transport, hello, None));
    }

    let mut owned_child = spawner(state_dir)?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut delay = Duration::from_millis(50);
    loop {
        match connect_local_ipc_framed(state_dir, client_name).await {
            Ok((transport, hello)) => return Ok((transport, hello, owned_child)),
            Err(err) => {
                if let Some(child) = owned_child.as_mut() {
                    if let Ok(Some(status)) = child.try_wait() {
                        return Err(anyhow!(
                            "Sheepcote Worker 子进程在 LocalIpc 就绪前已退出 ({status}): {err}"
                        ));
                    }
                }
                if Instant::now() >= deadline {
                    return Err(anyhow!(
                        "等待独立 Sheepcote Worker LocalIpc 就绪超时 (5s): {err}"
                    ));
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(200));
            }
        }
    }
}

/// 建立面向 Sheepcote Cloud 的标准帧化 WebSocket 客户端连接。
pub async fn connect_cloud_websocket(
    cloud_url: &str,
    bearer_token: Option<&str>,
    expected_tls_fingerprint: Option<&str>,
) -> Result<Box<dyn SessionTransport>> {
    sheepcote_transport::install_ring_crypto_provider();
    sheepcote_transport::http::client::connect_ws_direct(
        cloud_url,
        bearer_token,
        expected_tls_fingerprint,
        None,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheepcote_runtime::WorkerLocalSandbox;

    #[test]
    fn default_worker_config_permits_interactive_shell_and_worker_lock_is_exclusive() {
        let dir = std::env::temp_dir().join(format!("ewe_worker_cfg_test_{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = load_or_default_worker_config(&dir, None).unwrap();
        assert!(!cfg.machine_allowed_roots.is_empty());
        assert!(!cfg.allowed_exec_prefixes.is_empty());

        let sandbox = WorkerLocalSandbox::new(
            cfg.machine_allowed_roots.clone(),
            cfg.allowed_exec_prefixes.clone(),
            cfg.strip_env_prefixes.clone(),
        );
        #[cfg(unix)]
        {
            assert!(sandbox.validate_exec(&["sh".to_string()]).is_ok());
            assert!(sandbox.validate_exec(&["/bin/sh".to_string()]).is_ok());
            // 未在白名单中的任意危险命令仍被拒绝
            assert!(sandbox.validate_exec(&["rm".to_string(), "-rf".to_string()]).is_err());
        }

        // 排他锁验证：同目录二次获取返回 None
        let guard1 = WorkerLockGuard::try_acquire(&dir).unwrap();
        assert!(guard1.is_some());
        let guard2 = WorkerLockGuard::try_acquire(&dir).unwrap();
        assert!(guard2.is_none());
        drop(guard1);
        let guard3 = WorkerLockGuard::try_acquire(&dir).unwrap();
        assert!(guard3.is_some());

        drop(guard3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_scoping_matches_build_profile() {
        assert_eq!(is_worker_scoped_to_parent(), cfg!(debug_assertions));
    }

    #[cfg(unix)]
    #[test]
    fn owned_child_process_closes_stdin_and_exits_on_drop() {
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "cat >/dev/null"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut owned = OwnedChildProcess::new(child, "test-child");
        assert!(owned.try_wait().unwrap().is_none());
        owned.terminate();
        assert!(owned.id().is_none());
    }
}
