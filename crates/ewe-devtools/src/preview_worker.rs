//! 按需启动的独立无头预览子进程（`ewe _dev-preview`）：
//! - 宿主（尤其是桌面端）在未开启 Web 服务时，平时不监听任何 HTTP 端口；
//! - 仅在真正触发无头预览/截图/验收或桌面人工审阅弹窗时，按需 spawn `ewe _dev-preview`；
//! - 子进程只暴露 `/__dev/preview.{html,bundle.js,state,cmd}` 与 `/nsh/*` 静态资产，不初始化任何业务域或生产 API；
//! - 控制面通过父子进程私有 stdin/stdout NDJSON 管道通信；父进程退出（stdin EOF）时子进程自动退出，杜绝孤儿进程。

use crate::preview::{StandaloneMountReceipt, StandalonePreviewPayload, StandaloneTicketHandle};
use crate::preview_http::{
    self, MAX_PREVIEW_STATE_BODY_BYTES, PreviewHttpResponse, StandaloneTicketStore,
    generate_preview_ticket,
};
use crate::runtime_hooks::WebRuntimeHook;
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};

pub const NSH_WEB_VERSION: &str = "0.11.0";
pub const OFFICIAL_BROWSER_JS_FILES: &[&str] = &[
    "runtime.js",
    "rewrite.js",
    "bootstrap.js",
    "page.js",
    "realm.js",
    "loader.js",
    "web-bridge.js",
];

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const WORKER_START_TIMEOUT: Duration = Duration::from_secs(10);
const WORKER_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const WORKER_TERMINATE_WAIT: Duration = Duration::from_secs(2);
const ACCEPT_ERROR_INITIAL_BACKOFF: Duration = Duration::from_millis(50);
const ACCEPT_ERROR_MAX_BACKOFF: Duration = Duration::from_secs(1);

/// 按优先级选择一套完整的运行时，避免跨目录拼接不同版本的 WASM 与 JS。
pub fn nsh_runtime_search_dirs(cache_dir: &Path, web_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = web_dir {
        dirs.push(d.join("nsh"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin_dir) = exe.parent()
    {
        dirs.push(bin_dir.join("nsh"));
        if let Some(parent) = bin_dir.parent() {
            dirs.push(parent.join("Resources").join("nsh"));
        }
    }
    dirs.push(PathBuf::from("assets/web/nsh"));
    dirs.push(cache_dir.join("nsh-web"));
    dirs.into_iter()
        .find(|dir| is_runtime_dir_complete(dir))
        .into_iter()
        .collect()
}

pub fn is_runtime_dir_complete(dir: &Path) -> bool {
    let has_wasm = dir.join("nsh.wasm").is_file() || dir.join("nsh.wasm.gz").is_file();
    let has_entry = dir.join("nsh.js").is_file();
    let has_browser = OFFICIAL_BROWSER_JS_FILES
        .iter()
        .all(|f| dir.join("browser").join(f).is_file());
    if !(has_wasm && has_entry && has_browser) {
        return false;
    }
    match fs::read(dir.join("manifest.json")) {
        Ok(raw) => serde_json::from_slice::<serde_json::Value>(&raw)
            .is_ok_and(|m| m["nshPlatformWebVersion"] == NSH_WEB_VERSION),
        // 手动部署的官方资源没有 ewe 构建清单。
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    }
}

pub fn is_disk_web_runtime_ready(cache_dir: &Path, web_dir: Option<&Path>) -> bool {
    !nsh_runtime_search_dirs(cache_dir, web_dir).is_empty()
}

/// 供纯桌面宿主（未挂载 Web 服务时）探测磁盘 NSH Web 运行时的默认只读钩子。
pub struct DiskWebRuntimeProbe;

impl WebRuntimeHook for DiskWebRuntimeProbe {
    fn runtime_search_dirs(&self, cache_dir: &Path, public_dir: Option<&Path>) -> Vec<PathBuf> {
        nsh_runtime_search_dirs(cache_dir, public_dir)
    }

    fn browser_js_files(&self) -> &'static [&'static str] {
        OFFICIAL_BROWSER_JS_FILES
    }

    fn is_ready(&self, cache_dir: &Path, public_dir: Option<&Path>) -> bool {
        is_disk_web_runtime_ready(cache_dir, public_dir)
    }
}

// ---------------------------------------------------------------------------
// 父进程侧：按需拉起与管理 `_dev-preview` 子进程
// ---------------------------------------------------------------------------

struct RunningWorker {
    port: u16,
    alive: Arc<AtomicBool>,
    stdin_tx: mpsc::UnboundedSender<String>,
    pending_acks: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
    pending_receipts: Arc<Mutex<HashMap<String, oneshot::Sender<StandaloneMountReceipt>>>>,
    child: Mutex<Option<Child>>,
    rt_handle: tokio::runtime::Handle,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl RunningWorker {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn begin_terminate(&self) -> Option<Child> {
        self.alive.store(false, Ordering::Release);
        let _ = self.stdin_tx.send(json!({"cmd": "shutdown"}).to_string());
        if let Ok(mut tasks) = self.tasks.lock() {
            for t in tasks.drain(..) {
                t.abort();
            }
        }
        if let Ok(mut acks) = self.pending_acks.lock() {
            acks.clear();
        }
        if let Ok(mut receipts) = self.pending_receipts.lock() {
            receipts.clear();
        }
        self.child.lock().ok().and_then(|mut guard| guard.take())
    }

    fn terminate_sync(&self) {
        if let Some(child) = self.begin_terminate() {
            reap_child_sync(child, &self.rt_handle);
        }
    }

    async fn terminate(&self) {
        let Some(mut child) = self.begin_terminate() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let _ = child.start_kill();
        if tokio::time::timeout(WORKER_TERMINATE_WAIT, child.wait())
            .await
            .is_err()
        {
            log::warn!("[devtools-preview-worker] 等待预览子进程退出超时，转交后台回收");
            self.rt_handle.spawn(async move {
                let _ = child.wait().await;
            });
        }
    }
}

impl Drop for RunningWorker {
    fn drop(&mut self) {
        self.terminate_sync();
    }
}

fn reap_child_sync(mut child: Child, rt_handle: &tokio::runtime::Handle) {
    // 若子进程已退出，直接通过持有的 Child 句柄回收，不发送任何信号，避免按裸 PID 误杀复用进程。
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let _ = child.start_kill();
    let deadline = Instant::now() + WORKER_TERMINATE_WAIT;
    let mut step = Duration::from_millis(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                std::thread::sleep(step.min(deadline - now));
                step = (step * 2).min(Duration::from_millis(25));
            }
            Err(_) => return,
        }
    }
    log::warn!("[devtools-preview-worker] 同步等待预览子进程退出超时，转交后台回收");
    rt_handle.spawn(async move {
        let _ = child.wait().await;
    });
}

/// 父进程持有的按需预览子进程管理器。
pub struct PreviewWorkerManager {
    exe_path: PathBuf,
    rt_handle: tokio::runtime::Handle,
    launch_lock: AsyncMutex<()>,
    active: Mutex<Option<Arc<RunningWorker>>>,
}

impl PreviewWorkerManager {
    pub fn new(exe_path: PathBuf) -> Self {
        Self::with_runtime(exe_path, tokio::runtime::Handle::current())
    }

    pub fn with_runtime(exe_path: PathBuf, rt_handle: tokio::runtime::Handle) -> Self {
        Self {
            exe_path,
            rt_handle,
            launch_lock: AsyncMutex::new(()),
            active: Mutex::new(None),
        }
    }

    pub fn current_exe() -> Option<Self> {
        std::env::current_exe().ok().map(Self::new)
    }

    /// 供非异步调用方（如宿主交互终端 `review <previewId>`）同步签发子进程预览票据。
    pub fn issue_ticket_sync(
        &self,
        cache_dir: &Path,
        web_dir: Option<&Path>,
        payload: StandalonePreviewPayload,
    ) -> Result<(u16, StandaloneTicketHandle), &'static str> {
        self.issue_ticket_with_options_sync(cache_dir, web_dir, payload, false)
    }

    /// 供需要人类可刷新查看的场景（如 worktree / previewUrl 审阅）同步签发长效可复用票据。
    pub fn issue_ticket_with_options_sync(
        &self,
        cache_dir: &Path,
        web_dir: Option<&Path>,
        payload: StandalonePreviewPayload,
        reusable: bool,
    ) -> Result<(u16, StandaloneTicketHandle), &'static str> {
        let fut = self.issue_ticket_with_options(cache_dir, web_dir, payload, reusable);
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| self.rt_handle.block_on(fut))
        } else {
            self.rt_handle.block_on(fut)
        }
    }

    pub fn running_port(&self) -> Option<u16> {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .filter(|w| w.is_alive())
            .map(|w| w.port)
    }

    pub fn shutdown_sync(&self) {
        if let Some(worker) = self.active.lock().unwrap().take() {
            worker.terminate_sync();
        }
    }

    pub fn revoke_ticket(&self, ticket: &str) {
        let worker = self.active.lock().unwrap().clone();
        if let Some(w) = worker
            && w.is_alive()
        {
            w.pending_receipts.lock().unwrap().remove(ticket);
            let _ = w
                .stdin_tx
                .send(json!({"cmd": "revoke_ticket", "ticket": ticket}).to_string());
        }
    }

    async fn ensure_running(
        &self,
        cache_dir: &Path,
        web_dir: Option<&Path>,
    ) -> Result<Arc<RunningWorker>> {
        if let Some(w) = self.active.lock().unwrap().as_ref().filter(|w| w.is_alive()) {
            return Ok(Arc::clone(w));
        }
        let _guard = self.launch_lock.lock().await;
        if let Some(w) = self.active.lock().unwrap().as_ref().filter(|w| w.is_alive()) {
            return Ok(Arc::clone(w));
        }
        let old = self.active.lock().unwrap().take();
        if let Some(old) = old {
            old.terminate().await;
        }
        let worker = spawn_worker(&self.exe_path, cache_dir, web_dir, self.rt_handle.clone()).await?;
        *self.active.lock().unwrap() = Some(Arc::clone(&worker));
        log::info!(
            "[devtools-preview-worker] 按需启动独立预览子进程: http://127.0.0.1:{}",
            worker.port
        );
        Ok(worker)
    }

    /// 按需确保子进程就绪并签发一次性预览 Ticket（等待子进程确认落表后返回端口与句柄，消除竞态）。
    pub async fn issue_ticket(
        &self,
        cache_dir: &Path,
        web_dir: Option<&Path>,
        payload: StandalonePreviewPayload,
    ) -> Result<(u16, StandaloneTicketHandle), &'static str> {
        self.issue_ticket_with_options(cache_dir, web_dir, payload, false)
            .await
    }

    pub async fn issue_ticket_with_options(
        &self,
        cache_dir: &Path,
        web_dir: Option<&Path>,
        payload: StandalonePreviewPayload,
        reusable: bool,
    ) -> Result<(u16, StandaloneTicketHandle), &'static str> {
        let worker = self
            .ensure_running(cache_dir, web_dir)
            .await
            .map_err(|err| {
                log::warn!("[devtools-preview-worker] 启动预览子进程失败: {err:#}");
                "target_unavailable"
            })?;

        let ticket = generate_preview_ticket()?;

        let (ack_tx, ack_rx) = oneshot::channel();
        let (receipt_tx, receipt_rx) = oneshot::channel();
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<Value>(16);

        worker
            .pending_acks
            .lock()
            .unwrap()
            .insert(ticket.clone(), ack_tx);
        worker
            .pending_receipts
            .lock()
            .unwrap()
            .insert(ticket.clone(), receipt_tx);

        let issue_line = json!({
            "cmd": "issue_ticket",
            "ticket": ticket,
            "reusable": reusable,
            "payload": payload,
        })
        .to_string();

        if worker.stdin_tx.send(issue_line).is_err() {
            worker.pending_acks.lock().unwrap().remove(&ticket);
            worker.pending_receipts.lock().unwrap().remove(&ticket);
            return Err("target_unavailable");
        }

        let acked = tokio::time::timeout(WORKER_ACK_TIMEOUT, ack_rx)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(false);
        if !acked {
            worker.pending_acks.lock().unwrap().remove(&ticket);
            worker.pending_receipts.lock().unwrap().remove(&ticket);
            return Err("busy");
        }

        let fwd_stdin = worker.stdin_tx.clone();
        let fwd_ticket = ticket.clone();
        tokio::spawn(async move {
            while let Some(msg) = cmd_rx.recv().await {
                let line = json!({
                    "cmd": "send_cmd",
                    "ticket": fwd_ticket,
                    "msg": msg,
                })
                .to_string();
                if fwd_stdin.send(line).is_err() {
                    break;
                }
            }
        });

        Ok((
            worker.port,
            StandaloneTicketHandle {
                ticket,
                receipt_rx,
                cmd_tx,
            },
        ))
    }
}

impl Drop for PreviewWorkerManager {
    fn drop(&mut self) {
        self.shutdown_sync();
    }
}

async fn spawn_worker(
    exe_path: &Path,
    cache_dir: &Path,
    web_dir: Option<&Path>,
    rt_handle: tokio::runtime::Handle,
) -> Result<Arc<RunningWorker>> {
    let mut cmd = Command::new(exe_path);
    cmd.arg("_dev-preview")
        .arg("--cache-dir")
        .arg(cache_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    if let Some(dir) = web_dir {
        cmd.arg("--web-dir").arg(dir);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("拉起预览子进程失败: {}", exe_path.display()))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("预览子进程缺少 stdin 管道"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("预览子进程缺少 stdout 管道"))?;

    let mut lines = BufReader::new(stdout).lines();
    let first = tokio::time::timeout(WORKER_START_TIMEOUT, lines.next_line())
        .await
        .context("等待预览子进程就绪超时")?
        .context("读取预览子进程就绪事件失败")?
        .ok_or_else(|| anyhow::anyhow!("预览子进程在就绪前退出"))?;

    let ready: Value = serde_json::from_str(&first).context("解析预览子进程就绪事件失败")?;
    ensure!(
        ready["event"] == "ready",
        "预览子进程返回非预期事件: {ready}"
    );
    let port = ready["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0)
        .ok_or_else(|| anyhow::anyhow!("预览子进程返回无效端口: {ready}"))?;

    let alive = Arc::new(AtomicBool::new(true));
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
    let pending_acks: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let pending_receipts: Arc<Mutex<HashMap<String, oneshot::Sender<StandaloneMountReceipt>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let alive_writer = Arc::clone(&alive);
    let writer_task = tokio::spawn(async move {
        while let Some(mut line) = stdin_rx.recv().await {
            line.push('\n');
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        alive_writer.store(false, Ordering::Release);
    });

    let alive_reader = Arc::clone(&alive);
    let acks_reader = Arc::clone(&pending_acks);
    let receipts_reader = Arc::clone(&pending_receipts);
    let reader_task = tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match msg["event"].as_str() {
                Some("ticket_ack") => {
                    if let Some(ticket) = msg["ticket"].as_str()
                        && let Some(tx) = acks_reader.lock().unwrap().remove(ticket)
                    {
                        let _ = tx.send(msg["ok"].as_bool().unwrap_or(false));
                    }
                }
                Some("state") => {
                    if let Some(ticket) = msg["ticket"].as_str()
                        && let Some(state) = msg["state"].as_str()
                        && let Some(tx) = receipts_reader.lock().unwrap().remove(ticket)
                    {
                        let error = msg["error"].as_str().map(str::to_owned);
                        let _ = tx.send(StandaloneMountReceipt {
                            state: state.to_owned(),
                            error,
                        });
                    }
                }
                _ => {}
            }
        }
        alive_reader.store(false, Ordering::Release);
        acks_reader.lock().unwrap().clear();
        receipts_reader.lock().unwrap().clear();
    });

    Ok(Arc::new(RunningWorker {
        port,
        alive,
        stdin_tx,
        pending_acks,
        pending_receipts,
        child: Mutex::new(Some(child)),
        rt_handle,
        tasks: Mutex::new(vec![writer_task, reader_task]),
    }))
}

// ---------------------------------------------------------------------------
// 子进程侧：`ewe _dev-preview --cache-dir <dir> [--web-dir <dir>]`
// ---------------------------------------------------------------------------

struct WorkerState {
    port: u16,
    cache_dir: PathBuf,
    web_dir: Option<PathBuf>,
    tickets: StandaloneTicketStore,
    stdout_tx: mpsc::UnboundedSender<String>,
}

/// 独立预览子进程主入口（仅暴露 `/__dev/preview.*` 与 `/nsh/*`，父进程断开 stdin 时自动退出）。
pub async fn run_worker_cli(args: &[String]) -> Result<()> {
    let mut cache_dir = None;
    let mut web_dir = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--cache-dir" => cache_dir = iter.next().map(PathBuf::from),
            "--web-dir" => web_dir = iter.next().map(PathBuf::from),
            other => anyhow::bail!("_dev-preview 不支持参数: {other}"),
        }
    }
    let cache_dir = cache_dir.ok_or_else(|| anyhow::anyhow!("_dev-preview 缺少 --cache-dir"))?;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();

    let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
    let state = Arc::new(WorkerState {
        port,
        cache_dir,
        web_dir,
        tickets: StandaloneTicketStore::new(),
        stdout_tx: stdout_tx.clone(),
    });

    let stdout_task = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(mut line) = stdout_rx.recv().await {
            line.push('\n');
            if out.write_all(line.as_bytes()).await.is_err() || out.flush().await.is_err() {
                break;
            }
        }
    });

    let _ = stdout_tx.send(json!({"event": "ready", "port": port}).to_string());

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let ctrl_state = Arc::clone(&state);
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(cmd) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match cmd["cmd"].as_str() {
                Some("issue_ticket") => {
                    let ticket = cmd["ticket"].as_str().unwrap_or_default().to_owned();
                    let reusable = cmd["reusable"].as_bool().unwrap_or(false);
                    let ok = serde_json::from_value::<StandalonePreviewPayload>(
                        cmd["payload"].clone(),
                    )
                    .ok()
                    .is_some_and(|payload| {
                        ctrl_state
                            .tickets
                            .insert_external(ticket.clone(), payload, reusable)
                    });
                    let _ = ctrl_state
                        .stdout_tx
                        .send(json!({"event": "ticket_ack", "ticket": ticket, "ok": ok}).to_string());
                }
                Some("send_cmd") => {
                    if let Some(ticket) = cmd["ticket"].as_str() {
                        let _ = ctrl_state.tickets.send_cmd(ticket, cmd["msg"].clone());
                    }
                }
                Some("revoke_ticket") => {
                    if let Some(ticket) = cmd["ticket"].as_str() {
                        ctrl_state.tickets.revoke(ticket);
                    }
                }
                Some("shutdown") => break,
                _ => {}
            }
        }
        let _ = shutdown_tx.send(());
    });

    let mut backoff = ACCEPT_ERROR_INITIAL_BACKOFF;
    loop {
        tokio::select! {
            _ = &mut shutdown_rx => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        backoff = ACCEPT_ERROR_INITIAL_BACKOFF;
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            let _ = handle_http_conn(stream, st).await;
                        });
                    }
                    Err(err) => {
                        log::warn!(
                            "[devtools-preview-worker] accept 失败，{}ms 后重试: {err}",
                            backoff.as_millis()
                        );
                        tokio::select! {
                            _ = &mut shutdown_rx => break,
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(ACCEPT_ERROR_MAX_BACKOFF);
                    }
                }
            }
        }
    }

    drop(stdout_tx);
    let _ = tokio::time::timeout(Duration::from_millis(200), stdout_task).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// 极简 loopback HTTP/1.1 响应器（仅处理 `/__dev/preview.*` 与 `/nsh/*`）
// ---------------------------------------------------------------------------

struct RawHttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<RawHttpRequest>> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .context("http header timeout")??;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        ensure!(buf.len() <= MAX_HTTP_HEADER_BYTES, "http header too large");
    };

    let head_str = std::str::from_utf8(&buf[..header_end]).context("invalid http header utf-8")?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().unwrap_or_default();
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default();
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));

    let mut query = HashMap::new();
    for pair in raw_query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(k.to_owned(), v.to_owned());
    }

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    ensure!(content_len <= MAX_PREVIEW_STATE_BODY_BYTES, "body too large");

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        let want = (content_len - body.len()).min(tmp.len());
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp[..want]))
            .await
            .context("http body timeout")??;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);

    Ok(Some(RawHttpRequest {
        method,
        path: raw_path.to_owned(),
        query,
        headers,
        body,
    }))
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

async fn write_preview_response(stream: &mut TcpStream, resp: PreviewHttpResponse) -> Result<()> {
    write_response(stream, resp.status, resp.reason, &resp.headers, &resp.body).await
}

async fn handle_http_conn(mut stream: TcpStream, state: Arc<WorkerState>) -> Result<()> {
    let Some(req) = read_http_request(&mut stream).await? else {
        return Ok(());
    };

    if req.path.starts_with("/__dev/")
        && !preview_http::is_dev_loopback_host(
            req.headers.get("host").map(String::as_str),
            state.port,
        )
    {
        return write_response(&mut stream, 403, "Forbidden", &[], b"forbidden").await;
    }

    let ticket = req.query.get("ticket").map(String::as_str);
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/__dev/preview.html") => {
            let ready = is_disk_web_runtime_ready(&state.cache_dir, state.web_dir.as_deref());
            let resp = preview_http::handle_preview_html(
                &state.tickets,
                ready,
                ticket,
                state.web_dir.as_deref(),
            );
            write_preview_response(&mut stream, resp).await
        }
        ("GET", "/__dev/preview.bundle.js") => {
            let resp = preview_http::handle_preview_bundle(&state.tickets, ticket);
            write_preview_response(&mut stream, resp).await
        }
        ("GET", "/__dev/preview.harness.js") => {
            let resp = preview_http::handle_preview_harness(&state.tickets, ticket);
            write_preview_response(&mut stream, resp).await
        }
        ("POST", "/__dev/preview.state") => {
            let (resp, accepted) =
                preview_http::handle_preview_state(&state.tickets, ticket, &req.body);
            if let (Some(t), Some(receipt)) = (ticket, accepted) {
                let _ = state.stdout_tx.send(
                    json!({
                        "event": "state",
                        "ticket": t,
                        "state": receipt.state,
                        "error": receipt.error,
                    })
                    .to_string(),
                );
            }
            write_preview_response(&mut stream, resp).await
        }
        ("GET", "/__dev/preview.cmd") => {
            let resp = preview_http::handle_preview_cmd(&state.tickets, ticket).await;
            write_preview_response(&mut stream, resp).await
        }
        ("GET", "/nsh/nsh.wasm") => serve_nsh_wasm(&mut stream, &state, &req).await,
        ("GET", "/nsh/nsh.js") => serve_nsh_text(&mut stream, &state, "nsh.js").await,
        ("GET", path) if path.starts_with("/nsh/browser/") => {
            let file = &path["/nsh/browser/".len()..];
            if !OFFICIAL_BROWSER_JS_FILES.contains(&file) {
                write_response(&mut stream, 404, "Not Found", &[], b"not found").await
            } else {
                serve_nsh_text(&mut stream, &state, &format!("browser/{file}")).await
            }
        }
        _ => write_response(&mut stream, 404, "Not Found", &[], b"not found").await,
    }
}

async fn serve_nsh_wasm(
    stream: &mut TcpStream,
    state: &WorkerState,
    req: &RawHttpRequest,
) -> Result<()> {
    let accepts_gzip = req
        .headers
        .get("accept-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"));
    for base in nsh_runtime_search_dirs(&state.cache_dir, state.web_dir.as_deref()) {
        if let Ok(bytes) = fs::read(base.join("nsh.wasm")) {
            return write_response(
                stream,
                200,
                "OK",
                &[
                    ("Content-Type", "application/wasm"),
                    ("Cache-Control", "public, max-age=86400"),
                    ("Access-Control-Allow-Origin", "*"),
                ],
                &bytes,
            )
            .await;
        }
        if let Ok(gz_bytes) = fs::read(base.join("nsh.wasm.gz")) {
            if accepts_gzip {
                return write_response(
                    stream,
                    200,
                    "OK",
                    &[
                        ("Content-Type", "application/wasm"),
                        ("Content-Encoding", "gzip"),
                        ("Vary", "Accept-Encoding"),
                        ("Cache-Control", "public, max-age=86400"),
                        ("Access-Control-Allow-Origin", "*"),
                    ],
                    &gz_bytes,
                )
                .await;
            }
            let mut decoder = GzDecoder::new(gz_bytes.as_slice());
            let mut raw = Vec::new();
            if decoder.read_to_end(&mut raw).is_ok() {
                return write_response(
                    stream,
                    200,
                    "OK",
                    &[
                        ("Content-Type", "application/wasm"),
                        ("Vary", "Accept-Encoding"),
                        ("Cache-Control", "public, max-age=86400"),
                        ("Access-Control-Allow-Origin", "*"),
                    ],
                    &raw,
                )
                .await;
            }
        }
    }
    write_response(
        stream,
        503,
        "Service Unavailable",
        &[("Content-Type", "text/plain; charset=utf-8")],
        b"runtime_not_ready",
    )
    .await
}

async fn serve_nsh_text(stream: &mut TcpStream, state: &WorkerState, rel: &str) -> Result<()> {
    for base in nsh_runtime_search_dirs(&state.cache_dir, state.web_dir.as_deref()) {
        if let Ok(content) = fs::read(base.join(rel)) {
            return write_response(
                stream,
                200,
                "OK",
                &[
                    ("Content-Type", "text/javascript; charset=utf-8"),
                    ("Cache-Control", "public, max-age=86400"),
                    ("Access-Control-Allow-Origin", "*"),
                ],
                &content,
            )
            .await;
        }
    }
    write_response(
        stream,
        503,
        "Service Unavailable",
        &[("Content-Type", "text/plain; charset=utf-8")],
        b"runtime_not_ready",
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_worker_with_child(child: Child) -> RunningWorker {
        let (stdin_tx, _stdin_rx) = mpsc::unbounded_channel();
        RunningWorker {
            port: 0,
            alive: Arc::new(AtomicBool::new(true)),
            stdin_tx,
            pending_acks: Arc::new(Mutex::new(HashMap::new())),
            pending_receipts: Arc::new(Mutex::new(HashMap::new())),
            child: Mutex::new(Some(child)),
            rt_handle: tokio::runtime::Handle::current(),
            tasks: Mutex::new(Vec::new()),
        }
    }

    fn spawn_exiting_child() -> Child {
        #[cfg(unix)]
        {
            Command::new("sh")
                .args(["-c", "exit 0"])
                .kill_on_drop(true)
                .spawn()
                .expect("spawn short-lived child")
        }
        #[cfg(windows)]
        {
            Command::new("cmd")
                .args(["/C", "exit", "0"])
                .kill_on_drop(true)
                .spawn()
                .expect("spawn short-lived child")
        }
    }

    fn spawn_sleeping_child() -> Child {
        #[cfg(unix)]
        {
            Command::new("sleep")
                .arg("60")
                .kill_on_drop(true)
                .spawn()
                .expect("spawn sleeping child")
        }
        #[cfg(windows)]
        {
            Command::new("cmd")
                .args(["/C", "ping", "-n", "60", "127.0.0.1"])
                .kill_on_drop(true)
                .spawn()
                .expect("spawn sleeping child")
        }
    }

    #[tokio::test]
    async fn terminate_sync_kills_and_reaps_running_child_via_handle() {
        let child = spawn_sleeping_child();
        let pid = child.id().expect("child pid");
        let worker = make_worker_with_child(child);

        worker.terminate_sync();

        assert!(!worker.is_alive());
        assert!(worker.child.lock().unwrap().is_none());

        #[cfg(unix)]
        {
            let raw = i32::try_from(pid).unwrap();
            let p = rustix::process::Pid::from_raw(raw).unwrap();
            assert_eq!(
                rustix::process::test_kill_process(p),
                Err(rustix::io::Errno::SRCH),
                "child should be terminated and reaped (no zombie)"
            );
        }
        #[cfg(not(unix))]
        let _ = pid;

        // 幂等二次调用安全无副作用
        worker.terminate_sync();
    }

    #[tokio::test]
    async fn terminate_sync_reaps_already_exited_child_cleanly() {
        let child = spawn_exiting_child();
        let pid = child.id().expect("child pid");
        // 等待短生命周期子进程自行退出（尚未 wait，保持 zombie / 句柄有效）
        tokio::time::sleep(Duration::from_millis(100)).await;

        let worker = make_worker_with_child(child);
        worker.terminate_sync();

        assert!(!worker.is_alive());
        assert!(worker.child.lock().unwrap().is_none());

        #[cfg(unix)]
        {
            let raw = i32::try_from(pid).unwrap();
            let p = rustix::process::Pid::from_raw(raw).unwrap();
            assert_eq!(
                rustix::process::test_kill_process(p),
                Err(rustix::io::Errno::SRCH),
                "already-exited child should be reaped cleanly"
            );
        }
        #[cfg(not(unix))]
        let _ = pid;
    }

    #[tokio::test]
    async fn terminate_async_kills_and_reaps_running_child_via_handle() {
        let child = spawn_sleeping_child();
        let pid = child.id().expect("child pid");
        let worker = make_worker_with_child(child);

        worker.terminate().await;

        assert!(!worker.is_alive());
        assert!(worker.child.lock().unwrap().is_none());

        #[cfg(unix)]
        {
            let raw = i32::try_from(pid).unwrap();
            let p = rustix::process::Pid::from_raw(raw).unwrap();
            assert_eq!(
                rustix::process::test_kill_process(p),
                Err(rustix::io::Errno::SRCH),
                "child should be terminated and reaped"
            );
        }
        #[cfg(not(unix))]
        let _ = pid;
    }
}
