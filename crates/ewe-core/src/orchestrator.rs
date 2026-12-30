//! 宿主常开编排端点（`OrchestratorEndpoint`）：
//! - 绑定本机随机空闲端口 `127.0.0.1:0`（独立于 DevTools 开关，随 `AgentManager` 生命周期常开）；
//! - 协议：HTTP/1.1 `POST /rpc` + `Authorization: Bearer <256-bit token>` + `Transfer-Encoding: chunked` NDJSON 心跳流（每 10s 一帧）；
//! - 句柄文件：`state_dir/orchestrator/<conversation_id>.json`（Unix 0600 / dir 0700），每轮 `turn_start` 前原子覆写，回合结束立即吊销并清空；
//! - 统一在 ewe 宿主侧裁定权限上限（`child_max_access`）、`@ewe` 白名单 `bot_tag` 硬校验、兄弟 git worktree `cwd` 校验、模型家族路由与并发上限（6），
//!   再调用 Sheepcote 通用 RPC（`parent_session_id` / `cascade_cancel`），绝不向 Sheepcote 透传任何 ewe 产品语义。

use crate::{
    agent::{
        ActiveStreamMap, AgentManager, Conversation, HandoffRecord, HandoffTrigger,
        MAX_ORCHESTRATION_DEPTH, SessionScope, StepLink, StructuredHandoffInput, SubagentCarrier,
        THREAD_TYPE_CHAT, THREAD_TYPE_PROJECT, ThreadOrigin, cleanup_conversation_handoffs,
        collect_git_ground_truth, effective_context_tokens, extract_first_next_step,
        next_session_id, next_update_seq, normalize_handoff_markdown_with_ground_truth,
        now_epoch_ms, spawn_subagent_stream_consumer,
        spawn_turn_stream_consumer_with_session_streams, validate_and_render_structured_handoff,
        validate_handoff_payload, write_handoff_files,
    },
    bot::{BotStore, bot_can_spawn_subagents, bot_handoff_policy, bot_is_lonewolf},
    bridge::{AgentTurnState, Bridge, BridgeBusy, BridgeStreamOutgoing, TurnControlDecision},
    model_families::{ModelCatalogStore, ModelFamilyStore, ResolvedModelProvenance},
    snapshot::LiveSnapshotStore,
    trust::ProjectTrustStore,
};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

pub const MAX_ACTIVE_HOSTED_SUBAGENTS_PER_THREAD: usize = 6;
pub const SUBAGENT_PERMISSION_TIMEOUT_MS: u64 = 600_000;
pub const DEFAULT_SUBAGENT_WAIT_TIMEOUT_MS: u64 = 300_000;
pub const MAX_SUBAGENT_WAIT_TIMEOUT_MS: u64 = 600_000;
const HEARTBEAT_INTERVAL_SECS: u64 = 10;
const ACCEPT_ERROR_INITIAL_BACKOFF: Duration = Duration::from_millis(50);
const ACCEPT_ERROR_MAX_BACKOFF: Duration = Duration::from_secs(1);

fn agent_rpc_error(err: &anyhow::Error, fallback: &'static str) -> (&'static str, String) {
    if let Some(busy) = err.downcast_ref::<BridgeBusy>() {
        return (
            busy.kind(),
            format!("{busy} 不要让父任务持有资源等待子任务，请先返回父任务。"),
        );
    }
    (fallback, err.to_string())
}

trait AcceptSource {
    type Item: Send + 'static;

    fn accept_next(
        &mut self,
    ) -> impl std::future::Future<Output = std::io::Result<Self::Item>> + Send;
}

impl AcceptSource for TcpListener {
    type Item = (TcpStream, SocketAddr);

    async fn accept_next(&mut self) -> std::io::Result<Self::Item> {
        self.accept().await
    }
}

async fn run_accept_loop<A, F>(
    mut listener: A,
    initial_backoff: Duration,
    max_backoff: Duration,
    mut on_accept: F,
) where
    A: AcceptSource,
    F: FnMut(A::Item),
{
    let mut backoff = initial_backoff;
    loop {
        match listener.accept_next().await {
            Ok(item) => {
                backoff = initial_backoff;
                on_accept(item);
            }
            Err(err) => {
                log::warn!(
                    "[orchestrator] accept 失败，{}ms 后重试: {err}",
                    backoff.as_millis()
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(max_backoff);
            }
        }
    }
}

/// 写入 `state_dir/orchestrator/<conversation_id>.json` 的短期会话句柄（Unix 0600）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestratorHandleFile {
    pub endpoint: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub token: String,
}

/// 每次 `turn_start` 签发的 Bearer Token 绑定上下文。
#[derive(Debug, Clone)]
pub struct TurnTokenSpec {
    pub parent_conversation_id: String,
    pub turn_id: String,
    pub caller_depth: u8,
    pub caller_bot_tag: Option<String>,
    pub caller_read_only: bool,
    pub allow_thread_tools: bool,
    pub allow_subagent_tools: bool,
    /// 独狼模式专属开关：仅暴露 `handoff_commit` 工具，零暴露任何 Subagent / Thread 派发工具。
    pub allow_handoff_tools: bool,
    /// depth-0 硬只读协调者（`@ewe`）调用 `thread_spawn` 必须指定白名单 `bot_tag`，禁止省略。
    pub require_allowlisted_bot_tag_for_thread_spawn: bool,
    pub child_max_access: String,
    pub allowed_bots: Vec<String>,
    pub default_profile_id: Option<String>,
    pub default_cwd: Option<String>,
    pub default_machine_id: Option<String>,
    pub dev_mcp_spec: Option<Value>,
    pub dev_prompt_section: Option<String>,
}

/// Subagent 同步等待器的唤醒事件。
#[derive(Debug, Clone)]
pub enum SubagentWaitEvent {
    Running,
    Terminal {
        state: AgentTurnState,
        summary: Option<String>,
        error: Option<String>,
    },
    Promoted {
        promoted_thread_id: String,
    },
}

/// 构造 `ewe-orchestrator` MCP Server 描述（与 Sheepcote `McpServerSpec::Stdio` 兼容）。
pub fn orchestrator_mcp_server_spec(handle_path: &Path) -> Option<Value> {
    let exe = std::env::current_exe().ok()?;
    Some(json!({
        "transport": "stdio",
        "name": "ewe-orchestrator",
        "command": exe.to_string_lossy(),
        "args": ["orchestrator", "mcp"],
        "env": {
            "EWE_ORCHESTRATOR_HANDLE": handle_path.to_string_lossy(),
        }
    }))
}

pub fn orchestrator_handle_path(state_dir: &Path, conversation_id: &str) -> PathBuf {
    let safe: String = conversation_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let name = if safe.is_empty() {
        "session".to_string()
    } else {
        safe
    };
    state_dir
        .join("orchestrator")
        .join(format!("{name}.json"))
}

struct IssuedToken {
    token: String,
    spec: TurnTokenSpec,
}

#[derive(Default)]
struct TokenRegistry {
    /// `conversation_id -> TurnTokenSpec`（长期策略配置；回合结束吊销令牌时不清除，供父会话自动唤醒重签发）
    specs_by_conv: HashMap<String, TurnTokenSpec>,
    /// `conversation_id -> IssuedToken`（同一 Thread 仅允许最新一轮生效的一次性 Turn Token）
    tokens_by_conv: HashMap<String, IssuedToken>,
}

/// 宿主常开编排端点（与 `AgentManager` 同生命周期）。
pub struct OrchestratorEndpoint {
    addr: SocketAddr,
    state_dir: PathBuf,
    token_registry: Mutex<TokenRegistry>,
    /// `run_id -> watch::Sender<SubagentWaitEvent>`
    waiters: Mutex<HashMap<String, watch::Sender<SubagentWaitEvent>>>,
    manager: Arc<Mutex<AgentManager>>,
    bots: Arc<Mutex<BotStore>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    bridge: Mutex<Option<Arc<dyn Bridge>>>,
    model_families: Option<Arc<Mutex<ModelFamilyStore>>>,
    model_catalog: Option<Arc<Mutex<ModelCatalogStore>>>,
    trust: Option<Arc<Mutex<ProjectTrustStore>>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
}

impl OrchestratorEndpoint {
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        state_dir: PathBuf,
        manager: Arc<Mutex<AgentManager>>,
        bots: Arc<Mutex<BotStore>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        active_streams: ActiveStreamMap,
        bridge: Option<Arc<dyn Bridge>>,
        model_families: Option<Arc<Mutex<ModelFamilyStore>>>,
        model_catalog: Option<Arc<Mutex<ModelCatalogStore>>>,
        trust: Option<Arc<Mutex<ProjectTrustStore>>>,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Arc<Self>> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("绑定本机 Orchestrator Endpoint 端口失败")?;
        let addr = listener.local_addr()?;
        let endpoint = Arc::new(Self {
            addr,
            state_dir,
            token_registry: Mutex::new(TokenRegistry::default()),
            waiters: Mutex::new(HashMap::new()),
            manager,
            bots,
            snapshots,
            active_streams,
            bridge: Mutex::new(bridge),
            model_families,
            model_catalog,
            trust,
            on_changed,
        });

        endpoint.spawn_accept_loop(listener);

        log::info!("[orchestrator] 常开编排端点已就绪: http://{}", addr);
        Ok(endpoint)
    }

    /// 同步预绑定随机空闲端口（供同步 `AppContext::init` 构造，随后在 Tokio 运行时内调用 `spawn_listener` 启动监听）。
    #[allow(clippy::too_many_arguments)]
    pub fn bind_sync(
        state_dir: PathBuf,
        manager: Arc<Mutex<AgentManager>>,
        bots: Arc<Mutex<BotStore>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        active_streams: ActiveStreamMap,
        bridge: Option<Arc<dyn Bridge>>,
        model_families: Option<Arc<Mutex<ModelFamilyStore>>>,
        model_catalog: Option<Arc<Mutex<ModelCatalogStore>>>,
        trust: Option<Arc<Mutex<ProjectTrustStore>>>,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(Arc<Self>, std::net::TcpListener)> {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0")
            .context("绑定本机 Orchestrator Endpoint 端口失败")?;
        std_listener.set_nonblocking(true)?;
        let addr = std_listener.local_addr()?;
        let endpoint = Arc::new(Self {
            addr,
            state_dir,
            token_registry: Mutex::new(TokenRegistry::default()),
            waiters: Mutex::new(HashMap::new()),
            manager,
            bots,
            snapshots,
            active_streams,
            bridge: Mutex::new(bridge),
            model_families,
            model_catalog,
            trust,
            on_changed,
        });
        Ok((endpoint, std_listener))
    }

    /// 在 Tokio 运行时中启动已预绑定的监听循环。
    pub fn spawn_listener(self: &Arc<Self>, std_listener: std::net::TcpListener) -> Result<()> {
        let listener = TcpListener::from_std(std_listener)?;
        self.spawn_accept_loop(listener);
        log::info!("[orchestrator] 常开编排端点已就绪: http://{}", self.addr);
        Ok(())
    }

    fn spawn_accept_loop(self: &Arc<Self>, listener: TcpListener) {
        let server = Arc::clone(self);
        tokio::spawn(async move {
            run_accept_loop(
                listener,
                ACCEPT_ERROR_INITIAL_BACKOFF,
                ACCEPT_ERROR_MAX_BACKOFF,
                move |(stream, _peer)| {
                    let srv = Arc::clone(&server);
                    tokio::spawn(async move {
                        if let Err(err) = srv.handle_connection(stream).await {
                            log::debug!("[orchestrator] 连接处理结束: {err}");
                        }
                    });
                },
            )
            .await;
        });
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn endpoint_url(&self) -> String {
        format!("http://{}/rpc", self.addr)
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    fn current_bridge(&self) -> Option<Arc<dyn Bridge>> {
        self.bridge.lock().unwrap().clone()
    }

    /// 签发新一轮 Turn Token 并原子覆写 `state_dir/orchestrator/<conversation_id>.json`，
    /// 同时持久化更新该会话的长期编排策略（`specs_by_conv`）。
    pub fn issue_turn_token(&self, spec: TurnTokenSpec) -> Result<PathBuf> {
        let token = generate_bearer_token()?;
        let conv_id = spec.parent_conversation_id.clone();
        let turn_id = spec.turn_id.clone();
        let path = orchestrator_handle_path(&self.state_dir, &conv_id);
        let handle = OrchestratorHandleFile {
            endpoint: self.endpoint_url(),
            conversation_id: conv_id.clone(),
            turn_id,
            token: token.clone(),
        };
        write_private_json(&path, &handle)?;
        let mut guard = self.token_registry.lock().unwrap();
        guard.specs_by_conv.insert(conv_id.clone(), spec.clone());
        guard
            .tokens_by_conv
            .insert(conv_id, IssuedToken { token, spec });
        Ok(path)
    }

    /// 拿到后端真实 `turn_id` 后同步更新已签发 Token 的 `turn_id` 并覆写句柄文件（不轮换令牌本身）。
    pub fn update_token_turn_id(&self, conversation_id: &str, turn_id: &str) -> Result<()> {
        let mut guard = self.token_registry.lock().unwrap();
        if let Some(spec) = guard.specs_by_conv.get_mut(conversation_id) {
            spec.turn_id = turn_id.to_string();
        }
        let Some(entry) = guard.tokens_by_conv.get_mut(conversation_id) else {
            return Ok(());
        };
        entry.spec.turn_id = turn_id.to_string();
        let path = orchestrator_handle_path(&self.state_dir, conversation_id);
        let handle = OrchestratorHandleFile {
            endpoint: self.endpoint_url(),
            conversation_id: conversation_id.to_string(),
            turn_id: turn_id.to_string(),
            token: entry.token.clone(),
        };
        drop(guard);
        write_private_json(&path, &handle)
    }

    /// 自动唤醒父 Thread 前基于长期保留的策略重新签发一次性 Token（刷新 `turn_id` 并原子覆写句柄文件）。
    pub fn refresh_turn_token_for_resume(
        &self,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<Option<PathBuf>> {
        let existing_spec = self
            .token_registry
            .lock()
            .unwrap()
            .specs_by_conv
            .get(conversation_id)
            .cloned();
        let Some(mut spec) = existing_spec else {
            return Ok(None);
        };
        spec.turn_id = turn_id.to_string();
        self.issue_turn_token(spec).map(Some)
    }

    /// 检查指定会话当前是否存在活跃（未吊销）的一次性编排令牌。
    pub fn has_active_token(&self, conversation_id: &str) -> bool {
        self.token_registry
            .lock()
            .unwrap()
            .tokens_by_conv
            .contains_key(conversation_id)
    }

    /// 检查指定会话当前活跃编排令牌是否正好对应给定 `turn_id`。
    pub fn has_active_token_for_turn(&self, conversation_id: &str, turn_id: &str) -> bool {
        self.token_registry
            .lock()
            .unwrap()
            .tokens_by_conv
            .get(conversation_id)
            .is_some_and(|entry| entry.spec.turn_id == turn_id)
    }

    /// 回合结束或取消时立即吊销当前一次性 Token 并删除句柄文件，保留长期策略供后续自动唤醒重签发。
    pub fn revoke_turn_token(&self, conversation_id: &str, expected_turn_id: Option<&str>) {
        let mut guard = self.token_registry.lock().unwrap();
        let should_remove = match (guard.tokens_by_conv.get(conversation_id), expected_turn_id) {
            (Some(entry), Some(tid)) => entry.spec.turn_id == tid,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if should_remove {
            guard.tokens_by_conv.remove(conversation_id);
            let path = orchestrator_handle_path(&self.state_dir, conversation_id);
            let _ = std::fs::remove_file(path);
        }
    }

    /// 删除会话时吊销当前令牌、删除句柄文件、清理该会话的长期编排策略与私有 handoff 目录。
    pub fn forget_conversation(&self, conversation_id: &str) {
        let mut guard = self.token_registry.lock().unwrap();
        guard.specs_by_conv.remove(conversation_id);
        guard.tokens_by_conv.remove(conversation_id);
        drop(guard);
        let path = orchestrator_handle_path(&self.state_dir, conversation_id);
        let _ = std::fs::remove_file(path);
        cleanup_conversation_handoffs(&self.state_dir, conversation_id);
    }

    pub fn notify_subagent_waiter(&self, run_id: &str, event: SubagentWaitEvent) {
        let is_final = matches!(
            event,
            SubagentWaitEvent::Terminal { .. } | SubagentWaitEvent::Promoted { .. }
        );
        let mut map = self.waiters.lock().unwrap();
        if is_final {
            if let Some(tx) = map.remove(run_id) {
                let _ = tx.send(event);
            }
        } else if let Some(tx) = map.get(run_id) {
            let _ = tx.send(event);
        }
    }

    fn subscribe_waiter(&self, run_id: &str) -> watch::Receiver<SubagentWaitEvent> {
        let mut map = self.waiters.lock().unwrap();
        map.retain(|k, tx| k == run_id || tx.receiver_count() > 0);
        if let Some(tx) = map.get(run_id) {
            return tx.subscribe();
        }
        let (tx, rx) = watch::channel(SubagentWaitEvent::Running);
        map.insert(run_id.to_string(), tx);
        rx
    }

    fn cleanup_waiter_if_unused(&self, run_id: &str) {
        let mut map = self.waiters.lock().unwrap();
        if map
            .get(run_id)
            .is_some_and(|tx| tx.receiver_count() == 0)
        {
            map.remove(run_id);
        }
    }

    fn authenticate(&self, bearer: &str) -> Option<TurnTokenSpec> {
        let guard = self.token_registry.lock().unwrap();
        guard
            .tokens_by_conv
            .values()
            .find(|entry| ct_eq(&entry.token, bearer))
            .map(|entry| entry.spec.clone())
    }

    async fn handle_connection(self: Arc<Self>, stream: TcpStream) -> Result<()> {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        // 1. 解析 HTTP/1.1 请求行
        let mut req_line = String::new();
        if reader.read_line(&mut req_line).await? == 0 {
            return Ok(());
        }
        let parts: Vec<&str> = req_line.split_whitespace().collect();
        if parts.len() < 2 || parts[0] != "POST" || parts[1] != "/rpc" {
            write_http_json(&mut write_half, 404, &json!({ "ok": false, "error": "not_found" }))
                .await?;
            return Ok(());
        }

        // 2. 解析 Headers
        let mut content_length: usize = 0;
        let mut auth_bearer: Option<String> = None;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                if key == "content-length" {
                    content_length = val.parse().unwrap_or(0);
                } else if key == "authorization"
                    && let Some(tok) = val.strip_prefix("Bearer ").map(str::trim)
                {
                    auth_bearer = Some(tok.to_string());
                }
            }
        }

        let Some(token) = auth_bearer else {
            write_http_json(
                &mut write_half,
                401,
                &json!({ "ok": false, "error": "missing bearer token" }),
            )
            .await?;
            return Ok(());
        };
        let Some(spec) = self.authenticate(&token) else {
            write_http_json(
                &mut write_half,
                401,
                &json!({ "ok": false, "error": "invalid or revoked turn token" }),
            )
            .await?;
            return Ok(());
        };

        if content_length == 0 || content_length > 2 * 1024 * 1024 {
            write_http_json(
                &mut write_half,
                400,
                &json!({ "ok": false, "error": "invalid content-length" }),
            )
            .await?;
            return Ok(());
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).await?;
        let req_val: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(err) => {
                write_http_json(
                    &mut write_half,
                    400,
                    &json!({ "ok": false, "error": format!("invalid json: {err}") }),
                )
                .await?;
                return Ok(());
            }
        };

        // 3. 发送 HTTP/1.1 Chunked 响应头，支持长等待期间 10s 分块心跳流
        write_half
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await?;
        write_half.flush().await?;

        let method = req_val["method"].as_str().unwrap_or("");
        let params = req_val.get("params").cloned().unwrap_or_else(|| json!({}));

        let (hb_tx, mut hb_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let srv = Arc::clone(&self);
        let method_owned = method.to_string();
        let rpc_task = tokio::spawn(async move {
            srv.dispatch_rpc(&spec, &method_owned, params, hb_tx).await
        });

        let mut rpc_pin = Box::pin(rpc_task);
        let final_frame = loop {
            tokio::select! {
                Some(progress) = hb_rx.recv() => {
                    write_chunk_json(&mut write_half, &progress).await?;
                }
                res = &mut rpc_pin => {
                    while let Ok(progress) = hb_rx.try_recv() {
                        write_chunk_json(&mut write_half, &progress).await?;
                    }
                    break match res {
                        Ok(Ok(data)) => json!({ "type": "result", "ok": true, "data": data }),
                        Ok(Err((kind, msg))) => json!({ "type": "result", "ok": false, "error": { "kind": kind, "message": msg } }),
                        Err(err) => json!({ "type": "result", "ok": false, "error": { "kind": "internal", "message": err.to_string() } }),
                    };
                }
            }
        };

        write_chunk_json(&mut write_half, &final_frame).await?;
        write_half.write_all(b"0\r\n\r\n").await?;
        write_half.flush().await?;
        Ok(())
    }

    async fn dispatch_rpc(
        self: Arc<Self>,
        spec: &TurnTokenSpec,
        method: &str,
        params: Value,
        hb_tx: tokio::sync::mpsc::UnboundedSender<Value>,
    ) -> std::result::Result<Value, (&'static str, String)> {
        match method {
            "tools/list" => Ok(build_tools_list(spec)),
            "thread_spawn" => self.handle_thread_spawn(spec, params).await,
            "thread_message" => self.handle_thread_message(spec, params).await,
            "thread_cancel" => self.handle_thread_cancel(spec, params).await,
            "thread_status" => self.handle_thread_status(spec, params),
            "subagent_run" => self.handle_subagent_run(spec, params, hb_tx).await,
            "subagent_wait" => self.handle_subagent_wait(spec, params, hb_tx).await,
            "subagent_message" => self.handle_subagent_message(spec, params).await,
            "subagent_cancel" => self.handle_subagent_cancel(spec, params).await,
            "handoff_commit" => self.handle_handoff_commit(spec, params),
            other => Err(("unsupported_tool", format!("未知编排工具: {other}"))),
        }
    }

    async fn handle_thread_spawn(
        self: Arc<Self>,
        spec: &TurnTokenSpec,
        params: Value,
    ) -> std::result::Result<Value, (&'static str, String)> {
        if !spec.allow_thread_tools || spec.caller_depth >= MAX_ORCHESTRATION_DEPTH {
            return Err(("access_denied", "当前会话无权派发子 Thread".into()));
        }
        let prompt = params["prompt"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(("invalid_params", "缺少非空 prompt".into()))?
            .to_string();
        let title = params["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(("invalid_params", "缺少非空 title".into()))?
            .to_string();
        let raw_bot_tag = params
            .get("bot_tag")
            .and_then(Value::as_str)
            .map(|s| s.trim().trim_start_matches('@').to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        // 强制收紧 @ewe 边界：depth-0 硬只读协调者调用 thread_spawn 必须指定白名单 bot_tag，禁止省略创建可写 Thread
        if spec.require_allowlisted_bot_tag_for_thread_spawn {
            let Some(ref tag) = raw_bot_tag else {
                return Err((
                    "bot_tag_required",
                    "只读总控（@ewe）调用 thread_spawn 必须指定白名单 bot_tag（默认 \"coordinator\" 编排模式；用户明确要求独狼模式时传 \"lonewolf\"）"
                        .into(),
                ));
            };
            if !spec.allowed_bots.iter().any(|b| b == tag) {
                return Err((
                    "bot_not_allowed",
                    format!("bot_tag `{tag}` 不在宿主允许的白名单中"),
                ));
            }
        }

        let resolved_bot = raw_bot_tag
            .as_deref()
            .and_then(|t| self.bots.lock().unwrap().resolve_tag(t));
        if raw_bot_tag.is_some() && resolved_bot.is_none() {
            return Err((
                "bot_not_found",
                format!("未找到 Bot `@{}`", raw_bot_tag.as_deref().unwrap_or("")),
            ));
        }

        let child_depth = spec.caller_depth.saturating_add(1);
        let child_cwd = validate_child_cwd(
            spec.default_cwd.as_deref(),
            params.get("cwd").and_then(Value::as_str),
        )
        .map_err(|e| ("invalid_cwd", e.to_string()))?;

        let (disallowed, turn_access, session_access, bot_allows_spawn) =
            compute_bot_access_for_child(resolved_bot.as_ref(), child_depth, &spec.child_max_access);

        let (profile_id, resolved_model, resolved_effort, provenance) = self.resolve_model_routing(
            spec,
            resolved_bot.as_ref(),
            params.get("model_family").and_then(Value::as_str),
            params.get("model").and_then(Value::as_str),
            params.get("effort").and_then(Value::as_str),
            child_cwd.as_deref(),
        );
        let profile_id = profile_id
            .or_else(|| spec.default_profile_id.clone())
            .ok_or(("no_profile", "未解析到可用 Agent profile".into()))?;

        let br = self
            .current_bridge()
            .ok_or(("bridge_unavailable", "Sheepcote Bridge 未连接".into()))?;

        let new_thread_id = next_session_id();
        let tool_call_id = params
            .get("tool_call_id")
            .and_then(Value::as_str)
            .map(str::to_string);

        let is_lonewolf_child = resolved_bot.as_ref().is_some_and(bot_is_lonewolf);
        let lonewolf_bot_policy = resolved_bot.as_ref().and_then(bot_handoff_policy);

        // 若子 Thread 自身允许继续编排（如 @coordinator, child_depth=1）或为独狼模式（@lonewolf），
        // 为其签发独立 Orchestrator 句柄（独狼模式仅暴露 handoff_commit，零暴露派发工具）。
        let child_orch_handle = if is_lonewolf_child {
            self.issue_turn_token(TurnTokenSpec {
                parent_conversation_id: new_thread_id.clone(),
                turn_id: "pending".to_string(),
                caller_depth: child_depth,
                caller_bot_tag: resolved_bot.as_ref().map(|b| b.tag.clone()),
                caller_read_only: turn_access == "read_only",
                allow_thread_tools: false,
                allow_subagent_tools: false,
                allow_handoff_tools: true,
                require_allowlisted_bot_tag_for_thread_spawn: false,
                child_max_access: "read_only".to_string(),
                allowed_bots: Vec::new(),
                default_profile_id: Some(profile_id.clone()),
                default_cwd: child_cwd.clone(),
                default_machine_id: spec.default_machine_id.clone(),
                dev_mcp_spec: spec.dev_mcp_spec.clone(),
                dev_prompt_section: spec.dev_prompt_section.clone(),
            })
            .ok()
        } else if child_depth < MAX_ORCHESTRATION_DEPTH && bot_allows_spawn {
            self.issue_turn_token(TurnTokenSpec {
                parent_conversation_id: new_thread_id.clone(),
                turn_id: "pending".to_string(),
                caller_depth: child_depth,
                caller_bot_tag: resolved_bot.as_ref().map(|b| b.tag.clone()),
                caller_read_only: turn_access == "read_only",
                allow_thread_tools: true,
                allow_subagent_tools: true,
                allow_handoff_tools: false,
                require_allowlisted_bot_tag_for_thread_spawn: false,
                child_max_access: spec.child_max_access.clone(),
                allowed_bots: spec.allowed_bots.clone(),
                default_profile_id: Some(profile_id.clone()),
                default_cwd: child_cwd.clone(),
                default_machine_id: spec.default_machine_id.clone(),
                dev_mcp_spec: spec.dev_mcp_spec.clone(),
                dev_prompt_section: spec.dev_prompt_section.clone(),
            })
            .ok()
        } else {
            None
        };

        // 调用 Sheepcote 通用 session_open（不传 parent_session_id：一等独立 Thread！）
        let mut open_params = json!({
            "profile_id": profile_id,
            "access": session_access,
        });
        if let Some(ref m) = spec.default_machine_id {
            open_params["machine"] = json!(m);
        }
        if let Some(ref cwd) = child_cwd {
            open_params["cwd"] = json!(cwd);
        }
        if let Some(ref m) = resolved_model {
            open_params["model"] = json!(m);
        }
        let mut mcp_specs = Vec::new();
        if let Some(ref dev_spec) = spec.dev_mcp_spec {
            mcp_specs.push(dev_spec.clone());
        }
        if let Some(ref hpath) = child_orch_handle
            && let Some(mspec) = orchestrator_mcp_server_spec(hpath)
        {
            mcp_specs.push(mspec);
        }
        if !mcp_specs.is_empty() {
            open_params["mcp_servers"] = json!(mcp_specs);
        }

        let sess_val = br
            .rpc("agent.session_open", open_params)
            .await
            .map_err(|e| {
                self.revoke_turn_token(&new_thread_id, Some("pending"));
                agent_rpc_error(&e, "session_open_failed")
            })?;
        let backend_sid = sess_val["session_id"]
            .as_str()
            .ok_or(("session_open_failed", "响应缺少 session_id".into()))?
            .to_string();

        // 在 ewe 本地登记独立 Thread 并建立 BackendSessionRoute
        let initial_turn_id = {
            let mut guard = self.manager.lock().unwrap();
            let parent_conv = guard.get(&spec.parent_conversation_id);
            let parent_is_ewe = parent_conv.as_ref().is_some_and(|c| {
                c.scope == SessionScope::Ewe
                    || c.active_bot_tag
                        .as_deref()
                        .is_some_and(|t| t.trim_start_matches('@').eq_ignore_ascii_case("ewe"))
            });
            let resolved_scope = if parent_is_ewe {
                SessionScope::Ewe
            } else {
                parent_conv
                    .as_ref()
                    .map(|c| c.scope)
                    .unwrap_or(SessionScope::Code)
            };
            let parent_project_id = parent_conv.and_then(|c| c.project_id);
            let parent_dev_ctx = guard
                .dev_session_context(&spec.parent_conversation_id)
                .cloned();
            let thread_type = resolved_bot
                .as_ref()
                .map(|b| {
                    b.thread_type
                        .clone()
                        .unwrap_or_else(|| b.tag.to_ascii_lowercase())
                })
                .unwrap_or_else(|| {
                    if parent_project_id.is_some() || child_cwd.is_some() {
                        THREAD_TYPE_PROJECT.to_string()
                    } else {
                        THREAD_TYPE_CHAT.to_string()
                    }
                });
            let mut conv = Conversation::new(&new_thread_id);
            conv.scope = resolved_scope;
            conv.thread_type = thread_type;
            conv.origin = ThreadOrigin::Spawned {
                parent_thread_id: spec.parent_conversation_id.clone(),
                parent_tool_call_id: tool_call_id.clone(),
            };
            conv.title = title;
            conv.updated_at = next_update_seq();
            conv.project_id = parent_project_id;
            conv.active_bot_tag = resolved_bot.as_ref().map(|b| b.tag.clone());
            conv.model = resolved_model.clone();
            conv.effort = resolved_effort.clone();
            conv.last_model_provenance = provenance;
            conv.orchestration_depth = child_depth;
            conv.turn_state = Some(AgentTurnState::Running);
            if is_lonewolf_child {
                conv.ensure_lone_wolf_mode(lonewolf_bot_policy);
            }
            guard.conversations.insert(new_thread_id.clone(), conv);
            guard.set_backend_binding(
                &new_thread_id,
                backend_sid.clone(),
                spec.default_machine_id.clone(),
                Some(profile_id.clone()),
                child_cwd.clone(),
            );
            guard.set_session_access(&new_thread_id, session_access);
            guard.set_disallowed_tools(&new_thread_id, disallowed);
            guard.set_session_orchestrator_mcp(&new_thread_id, child_orch_handle.clone());
            if let Some(dctx) = parent_dev_ctx {
                guard.set_dev_session_context(&new_thread_id, dctx);
            }
            let (turn_id, _) = guard.record_spawned_initial_turn(
                &new_thread_id,
                resolved_bot.as_ref().map(|b| b.tag.clone()),
                prompt.clone(),
            );
            if let Some(ref tc) = tool_call_id {
                guard.link_tool_step(
                    &spec.parent_conversation_id,
                    &spec.turn_id,
                    tc,
                    StepLink::Thread {
                        thread_id: new_thread_id.clone(),
                    },
                );
            }
            guard.sync_snapshot(&mut self.snapshots.lock().unwrap());
            turn_id
        };
        (self.on_changed)();

        // 装配子 Thread 提示词并发起 turn_start
        let mut sections = Vec::new();
        if let Some(ref b) = resolved_bot
            && !b.system_prompt.trim().is_empty()
        {
            sections.push(format!("[Bot: @{}]\n{}", b.tag, b.system_prompt.trim()));
        }
        if let Some(ref dev_sec) = spec.dev_prompt_section {
            sections.push(dev_sec.clone());
        }
        sections.push(prompt);
        let mut start_params = json!({
            "session_id": backend_sid,
            "prompt": [{ "type": "text", "text": sections.join("\n\n") }],
            "access": turn_access,
            "permission_timeout_ms": SUBAGENT_PERMISSION_TIMEOUT_MS,
        });
        if let Some(ref m) = resolved_model {
            start_params["model"] = json!(m);
        }
        if let Some(ref e) = resolved_effort {
            start_params["effort"] = json!(e);
        }

        let start_val = match br.rpc("agent.turn_start", start_params).await {
            Ok(v) => v,
            Err(e) => {
                self.revoke_turn_token(&new_thread_id, Some("pending"));
                // RPC 等待期间用户可能已删除或接管该 Thread，只结束仍在等待的首轮。
                let mut guard = self.manager.lock().unwrap();
                if guard.conversations.get(&new_thread_id).is_some_and(|conv| {
                    conv.turn_state == Some(AgentTurnState::Running)
                        && conv.messages.last().and_then(|m| m.turn_id.as_ref())
                            == Some(&initial_turn_id)
                }) {
                    guard.set_turn_state(&new_thread_id, AgentTurnState::Failed);
                    guard.sync_snapshot(&mut self.snapshots.lock().unwrap());
                    drop(guard);
                    (self.on_changed)();
                }
                return Err(agent_rpc_error(&e, "turn_start_failed"));
            }
        };
        let turn_id = start_val["turn_id"]
            .as_str()
            .unwrap_or("turn-spawned")
            .to_string();
        if child_orch_handle.is_some() {
            let _ = self.update_token_turn_id(&new_thread_id, &turn_id);
        }
        if let Ok(stream) = br
            .open_stream(
                "agent.turn_attach",
                json!({ "session_id": backend_sid, "turn_id": turn_id }),
            )
            .await
        {
            spawn_turn_stream_consumer_with_session_streams(
                new_thread_id.clone(),
                turn_id.clone(),
                stream,
                Some(Arc::clone(&br)),
                Arc::clone(&self.manager),
                Arc::clone(&self.snapshots),
                Arc::clone(&self.active_streams),
                None,
                Some(Arc::clone(&self)),
                Arc::clone(&self.on_changed),
            );
        }

        Ok(json!({
            "thread_id": new_thread_id,
            "turn_id": turn_id,
            "state": "running",
        }))
    }

    async fn handle_thread_message(
        self: Arc<Self>,
        spec: &TurnTokenSpec,
        params: Value,
    ) -> std::result::Result<Value, (&'static str, String)> {
        if !spec.allow_thread_tools {
            return Err(("access_denied", "当前会话无权操作子 Thread".into()));
        }
        let thread_id = params["thread_id"]
            .as_str()
            .ok_or(("invalid_params", "缺少 thread_id".into()))?;
        let prompt = params["prompt"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(("invalid_params", "缺少 prompt".into()))?;
        let steer = params["steer"].as_bool().unwrap_or(false);

        let (backend_sid, turn_access) = {
            let guard = self.manager.lock().unwrap();
            let conv = guard
                .get(thread_id)
                .ok_or(("not_found", format!("Thread `{thread_id}` 不存在")))?;
            let owned = matches!(
                &conv.origin,
                ThreadOrigin::Spawned { parent_thread_id, .. }
                    if parent_thread_id == &spec.parent_conversation_id
            );
            if !owned {
                return Err(("access_denied", "无权向非本会话派发的 Thread 发送消息".into()));
            }
            let sid = conv
                .backend_session_id
                .clone()
                .ok_or(("not_bound", "目标 Thread 尚未绑定后端会话".into()))?;
            let is_ro = !guard.disallowed_tools(thread_id).is_empty()
                && crate::agent::AgentManager::disallowed_tools(&guard, thread_id)
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case("write") || t.eq_ignore_ascii_case("edit"));
            (sid, if is_ro { Some("read_only") } else { None })
        };

        let br = self
            .current_bridge()
            .ok_or(("bridge_unavailable", "Sheepcote Bridge 未连接".into()))?;
        let mut rpc_params = json!({
            "session_id": backend_sid,
            "prompt": [{ "type": "text", "text": prompt }],
        });
        if let Some(acc) = turn_access {
            rpc_params["access"] = json!(acc);
        }
        let method = if steer {
            rpc_params["delivery"] = json!("steer");
            "agent.turn_steer"
        } else {
            "agent.turn_start"
        };
        let mut issued_resume_token = false;
        if !steer {
            match self.refresh_turn_token_for_resume(thread_id, "thread-message") {
                Ok(Some(_)) => {
                    issued_resume_token = true;
                }
                Ok(None) => {}
                Err(err) => {
                    log::warn!(
                        "[orchestrator] thread_message conv={thread_id} 重签发编排令牌失败: {err}"
                    );
                }
            }
        }
        let res = match br.rpc(method, rpc_params).await {
            Ok(v) => v,
            Err(e) => {
                if issued_resume_token {
                    self.revoke_turn_token(thread_id, Some("thread-message"));
                }
                return Err(agent_rpc_error(&e, "rpc_failed"));
            }
        };
        let steer_mode = res.get("mode").and_then(Value::as_str);
        let turn_id = res["turn_id"].as_str().unwrap_or("").to_string();
        if issued_resume_token {
            if !turn_id.is_empty() {
                let _ = self.update_token_turn_id(thread_id, &turn_id);
            } else {
                self.revoke_turn_token(thread_id, Some("thread-message"));
            }
        } else if steer
            && steer_mode != Some("queued")
            && !turn_id.is_empty()
            && !self.has_active_token(thread_id)
        {
            let _ = self.refresh_turn_token_for_resume(thread_id, &turn_id);
        }
        if !turn_id.is_empty()
            && !steer
            && let Ok(stream) = br
                .open_stream(
                    "agent.turn_attach",
                    json!({ "session_id": backend_sid, "turn_id": turn_id }),
                )
                .await
        {
            spawn_turn_stream_consumer_with_session_streams(
                thread_id.to_string(),
                turn_id.clone(),
                stream,
                Some(Arc::clone(&br)),
                Arc::clone(&self.manager),
                Arc::clone(&self.snapshots),
                Arc::clone(&self.active_streams),
                None,
                Some(Arc::clone(&self)),
                Arc::clone(&self.on_changed),
            );
        }
        Ok(json!({ "thread_id": thread_id, "turn_id": turn_id, "ok": true }))
    }

    async fn handle_thread_cancel(
        self: Arc<Self>,
        spec: &TurnTokenSpec,
        params: Value,
    ) -> std::result::Result<Value, (&'static str, String)> {
        if !spec.allow_thread_tools {
            return Err(("access_denied", "当前会话无权取消子 Thread".into()));
        }
        let thread_id = params["thread_id"]
            .as_str()
            .ok_or(("invalid_params", "缺少 thread_id".into()))?;
        let reason = params.get("reason").and_then(Value::as_str);

        let (backend_sid, active_tid) = {
            let guard = self.manager.lock().unwrap();
            let conv = guard
                .get(thread_id)
                .ok_or(("not_found", format!("Thread `{thread_id}` 不存在")))?;
            let owned = matches!(
                &conv.origin,
                ThreadOrigin::Spawned { parent_thread_id, .. }
                    if parent_thread_id == &spec.parent_conversation_id
            );
            if !owned {
                return Err(("access_denied", "无权取消非本会话派发的 Thread".into()));
            }
            (conv.backend_session_id, conv.active_turn_id)
        };
        if let (Some(br), Some(sid), Some(tid)) = (self.current_bridge(), backend_sid, active_tid) {
            let _ = br
                .rpc(
                    "agent.turn_cancel",
                    json!({ "session_id": sid, "turn_id": tid, "reason": reason }),
                )
                .await;
        }
        {
            let mut guard = self.manager.lock().unwrap();
            guard.mark_explicit_cancel(thread_id, None);
            guard.set_turn_state(thread_id, AgentTurnState::Cancelled);
            guard.sync_snapshot(&mut self.snapshots.lock().unwrap());
        }
        (self.on_changed)();
        Ok(json!({ "thread_id": thread_id, "cancelled": true }))
    }

    fn handle_thread_status(
        &self,
        spec: &TurnTokenSpec,
        params: Value,
    ) -> std::result::Result<Value, (&'static str, String)> {
        let thread_id = params["thread_id"]
            .as_str()
            .ok_or(("invalid_params", "缺少 thread_id".into()))?;
        let guard = self.manager.lock().unwrap();
        let conv = guard
            .get(thread_id)
            .ok_or(("not_found", format!("Thread `{thread_id}` 不存在")))?;
        let owned = matches!(
            &conv.origin,
            ThreadOrigin::Spawned { parent_thread_id, .. }
                | ThreadOrigin::Promoted { parent_thread_id, .. }
                if parent_thread_id == &spec.parent_conversation_id
        );
        if !owned {
            return Err(("access_denied", "无权查询非本会话派发的 Thread".into()));
        }
        let summary = conv
            .messages
            .iter()
            .rev()
            .find(|m| m.role == crate::agent::MessageRole::Assistant && !m.content.trim().is_empty())
            .map(|m| m.content.chars().take(1200).collect::<String>());
        Ok(json!({
            "thread_id": conv.id,
            "title": conv.title,
            "state": conv.turn_state,
            "concluded": conv.concluded,
            "pending_permissions": conv.pending_permissions.len(),
            "summary": summary,
        }))
    }

    async fn handle_subagent_run(
        self: Arc<Self>,
        spec: &TurnTokenSpec,
        params: Value,
        hb_tx: tokio::sync::mpsc::UnboundedSender<Value>,
    ) -> std::result::Result<Value, (&'static str, String)> {
        if !spec.allow_subagent_tools || spec.caller_depth >= MAX_ORCHESTRATION_DEPTH {
            return Err(("access_denied", "当前会话无权派发 Subagent".into()));
        }
        let prompt = params["prompt"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(("invalid_params", "缺少非空 prompt".into()))?
            .to_string();
        let role_label = params["role_label"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(("invalid_params", "缺少非空 role_label".into()))?
            .to_string();
        let title = params
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| role_label.clone());
        let background = params
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let tool_call_id = params
            .get("tool_call_id")
            .and_then(Value::as_str)
            .map(str::to_string);

        // 1. 并发上限护栏（默认单 Thread 最多 6 个活跃 Hosted Subagent）
        let (parent_backend_sid, active_count) = {
            let guard = self.manager.lock().unwrap();
            let active = guard
                .active_hosted_subagent_runs(&spec.parent_conversation_id)
                .len();
            let sid = guard
                .get(&spec.parent_conversation_id)
                .and_then(|c| c.backend_session_id);
            (sid, active)
        };
        if active_count >= MAX_ACTIVE_HOSTED_SUBAGENTS_PER_THREAD {
            return Err((
                "concurrency_limit",
                format!("单 Thread 并发活跃 Subagent 已达上限 ({MAX_ACTIVE_HOSTED_SUBAGENTS_PER_THREAD})"),
            ));
        }

        // 2. 权限上限（fail-closed）与 cwd 校验（放行同一 Git 主仓库下的兄弟 worktree）
        let requested_access = params
            .get("access")
            .and_then(Value::as_str)
            .unwrap_or("read_only");
        let effective_access = clamp_access(requested_access, &spec.child_max_access)
            .map_err(|e| ("access_denied", e.to_string()))?;
        let child_cwd = validate_child_cwd(
            spec.default_cwd.as_deref(),
            params.get("cwd").and_then(Value::as_str),
        )
        .map_err(|e| ("invalid_cwd", e.to_string()))?;

        let (profile_id, resolved_model, resolved_effort, provenance) = self.resolve_model_routing(
            spec,
            None,
            params.get("model_family").and_then(Value::as_str),
            params.get("model").and_then(Value::as_str),
            params.get("effort").and_then(Value::as_str),
            child_cwd.as_deref(),
        );
        let profile_id = profile_id
            .or_else(|| spec.default_profile_id.clone())
            .ok_or(("no_profile", "未解析到可用 Agent profile".into()))?;

        let br = self
            .current_bridge()
            .ok_or(("bridge_unavailable", "Sheepcote Bridge 未连接".into()))?;

        // 3. 调 Sheepcote 通用 session_open（带 parent_session_id + cascade_cancel: !background，零 ewe 语义字段）
        let mut open_params = json!({
            "profile_id": profile_id,
            "access": effective_access,
            "cascade_cancel": !background,
        });
        if let Some(ref psid) = parent_backend_sid {
            open_params["parent_session_id"] = json!(psid);
        }
        if let Some(ref m) = spec.default_machine_id {
            open_params["machine"] = json!(m);
        }
        if let Some(ref cwd) = child_cwd {
            open_params["cwd"] = json!(cwd);
        }
        if let Some(ref m) = resolved_model {
            open_params["model"] = json!(m);
        }
        if let Some(ref dev_spec) = spec.dev_mcp_spec {
            open_params["mcp_servers"] = json!([dev_spec]);
        }

        let sess_val = br
            .rpc("agent.session_open", open_params)
            .await
            .map_err(|e| agent_rpc_error(&e, "session_open_failed"))?;
        let sub_backend_sid = sess_val["session_id"]
            .as_str()
            .ok_or(("session_open_failed", "响应缺少 session_id".into()))?
            .to_string();

        // 4. 先在 ewe 本地登记 SubagentRun 并建立 BackendSessionRoute
        let (run_id, mut wait_rx) = {
            let mut guard = self.manager.lock().unwrap();
            let r = guard.register_hosted_subagent_run(
                &spec.parent_conversation_id,
                &spec.turn_id,
                tool_call_id,
                title,
                Some(role_label),
                child_cwd,
                sub_backend_sid.clone(),
                None,
                Some(profile_id),
                spec.default_machine_id.clone(),
                Some(effective_access.to_string()),
                background,
                provenance,
                Some(prompt.clone()),
            );
            guard.sync_snapshot(&mut self.snapshots.lock().unwrap());
            let rx = (!background).then(|| self.subscribe_waiter(&r.id));
            (r.id, rx)
        };
        (self.on_changed)();

        // 5. 发起 turn_start（显式传 permission_timeout_ms = 600_000）并挂载子流
        let full_prompt = match &spec.dev_prompt_section {
            Some(sec) => format!("{sec}\n\n{prompt}"),
            None => prompt,
        };
        let mut start_params = json!({
            "session_id": sub_backend_sid,
            "prompt": [{ "type": "text", "text": full_prompt }],
            "access": effective_access,
            "permission_timeout_ms": SUBAGENT_PERMISSION_TIMEOUT_MS,
        });
        if let Some(ref m) = resolved_model {
            start_params["model"] = json!(m);
        }
        if let Some(ref e) = resolved_effort {
            start_params["effort"] = json!(e);
        }

        let start_val = match br.rpc("agent.turn_start", start_params).await {
            Ok(v) => v,
            Err(e) => {
                let (kind, error) = agent_rpc_error(&e, "turn_start_failed");
                {
                    let mut guard = self.manager.lock().unwrap();
                    guard.set_subagent_state(
                        &spec.parent_conversation_id,
                        &run_id,
                        AgentTurnState::Failed,
                        Some(error.clone()),
                    );
                    guard.sync_snapshot(&mut self.snapshots.lock().unwrap());
                }
                self.notify_subagent_waiter(
                    &run_id,
                    SubagentWaitEvent::Terminal {
                        state: AgentTurnState::Failed,
                        summary: None,
                        error: Some(error.clone()),
                    },
                );
                (self.on_changed)();
                return Err((kind, error));
            }
        };
        let sub_turn_id = start_val["turn_id"]
            .as_str()
            .unwrap_or("turn-sub")
            .to_string();

        if let Ok(stream) = br
            .open_stream(
                "agent.turn_attach",
                json!({ "session_id": sub_backend_sid, "turn_id": sub_turn_id }),
            )
            .await
        {
            spawn_subagent_stream_consumer(
                spec.parent_conversation_id.clone(),
                run_id.clone(),
                sub_backend_sid,
                sub_turn_id,
                stream,
                Some(Arc::clone(&br)),
                Arc::clone(&self.manager),
                Arc::clone(&self.snapshots),
                Arc::clone(&self.active_streams),
                Some(Arc::clone(&self)),
                Arc::clone(&self.on_changed),
            );
        }

        if background {
            return Ok(json!({
                "run_id": run_id,
                "state": "running",
                "background": true,
            }));
        }

        let timeout_ms = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_SUBAGENT_WAIT_TIMEOUT_MS)
            .clamp(100, MAX_SUBAGENT_WAIT_TIMEOUT_MS);
        let rx = wait_rx
            .as_mut()
            .expect("foreground subagent run must have a waiter");
        let res = self
            .wait_for_subagent(&spec.parent_conversation_id, &run_id, rx, timeout_ms, hb_tx)
            .await;
        drop(wait_rx);
        self.cleanup_waiter_if_unused(&run_id);
        res
    }

    async fn handle_subagent_wait(
        self: Arc<Self>,
        spec: &TurnTokenSpec,
        params: Value,
        hb_tx: tokio::sync::mpsc::UnboundedSender<Value>,
    ) -> std::result::Result<Value, (&'static str, String)> {
        let run_id = params["run_id"]
            .as_str()
            .ok_or(("invalid_params", "缺少 run_id".into()))?
            .to_string();
        let timeout_ms = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_SUBAGENT_WAIT_TIMEOUT_MS)
            .clamp(100, MAX_SUBAGENT_WAIT_TIMEOUT_MS);

        // 持 manager 锁检查终态/Promote，并在释放锁前注册 waiter，消除检查与订阅之间的丢失唤醒竞态
        let mut wait_rx = {
            let guard = self.manager.lock().unwrap();
            let run = guard
                .get_subagent_run(&spec.parent_conversation_id, &run_id)
                .ok_or(("not_found", format!("SubagentRun `{run_id}` 不存在")))?;
            if let Some(promoted_id) = run.promoted_thread_id {
                return Ok(json!({
                    "run_id": run_id,
                    "state": "promoted",
                    "promoted_thread_id": promoted_id,
                }));
            }
            if run.is_terminal() {
                return Ok(json!({
                    "run_id": run_id,
                    "state": run.state,
                    "summary": run.summary,
                    "error_message": run.error_message,
                }));
            }
            self.subscribe_waiter(&run_id)
        };

        let res = self
            .wait_for_subagent(
                &spec.parent_conversation_id,
                &run_id,
                &mut wait_rx,
                timeout_ms,
                hb_tx,
            )
            .await;
        drop(wait_rx);
        self.cleanup_waiter_if_unused(&run_id);
        res
    }

    async fn wait_for_subagent(
        &self,
        parent_conv_id: &str,
        run_id: &str,
        wait_rx: &mut watch::Receiver<SubagentWaitEvent>,
        timeout_ms: u64,
        hb_tx: tokio::sync::mpsc::UnboundedSender<Value>,
    ) -> std::result::Result<Value, (&'static str, String)> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut ticker = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
        ticker.tick().await; // 跳过首次立即触发
        let mut tick_count: u64 = 0;

        loop {
            match wait_rx.borrow().clone() {
                SubagentWaitEvent::Promoted { promoted_thread_id } => {
                    return Ok(json!({
                        "run_id": run_id,
                        "state": "promoted",
                        "promoted_thread_id": promoted_thread_id,
                    }));
                }
                SubagentWaitEvent::Terminal {
                    state,
                    summary,
                    error,
                } => {
                    return Ok(json!({
                        "run_id": run_id,
                        "state": state,
                        "summary": summary,
                        "error_message": error,
                    }));
                }
                SubagentWaitEvent::Running => {}
            }

            tokio::select! {
                changed = wait_rx.changed() => {
                    if changed.is_err() {
                        match wait_rx.borrow().clone() {
                            SubagentWaitEvent::Promoted { promoted_thread_id } => {
                                return Ok(json!({
                                    "run_id": run_id,
                                    "state": "promoted",
                                    "promoted_thread_id": promoted_thread_id,
                                }));
                            }
                            SubagentWaitEvent::Terminal {
                                state,
                                summary,
                                error,
                            } => {
                                return Ok(json!({
                                    "run_id": run_id,
                                    "state": state,
                                    "summary": summary,
                                    "error_message": error,
                                }));
                            }
                            SubagentWaitEvent::Running => break,
                        }
                    }
                }
                _ = ticker.tick() => {
                    tick_count += 1;
                    let _ = hb_tx.send(json!({
                        "type": "progress",
                        "progress": tick_count,
                        "message": format!("waiting for subagent {run_id}"),
                    }));
                }
                _ = tokio::time::sleep_until(deadline) => {
                    // 审批超时优雅挂起：若当前处于 waiting_permission，由父 Thread 置 awaiting_subagents_resume = true
                    let mut guard = self.manager.lock().unwrap();
                    let cur_state = guard
                        .get_subagent_run(parent_conv_id, run_id)
                        .map(|r| r.state)
                        .unwrap_or(AgentTurnState::Running);
                    if cur_state == AgentTurnState::WaitingPermission
                        && let Some(parent) = guard.conversations.get_mut(parent_conv_id)
                    {
                        parent.awaiting_subagents_resume = true;
                        guard.save_to_disk();
                        guard.sync_snapshot(&mut self.snapshots.lock().unwrap());
                    }
                    return Ok(json!({
                        "run_id": run_id,
                        "state": cur_state,
                        "timed_out": true,
                    }));
                }
            }
        }

        let guard = self.manager.lock().unwrap();
        let run = guard.get_subagent_run(parent_conv_id, run_id);
        Ok(json!({
            "run_id": run_id,
            "state": run.as_ref().map(|r| r.state),
            "summary": run.as_ref().and_then(|r| r.summary.clone()),
        }))
    }

    async fn handle_subagent_message(
        self: Arc<Self>,
        spec: &TurnTokenSpec,
        params: Value,
    ) -> std::result::Result<Value, (&'static str, String)> {
        let run_id = params["run_id"]
            .as_str()
            .ok_or(("invalid_params", "缺少 run_id".into()))?
            .to_string();
        let prompt = params["prompt"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(("invalid_params", "缺少非空 prompt".into()))?
            .to_string();
        let steer = params["steer"].as_bool().unwrap_or(false);

        // 护栏：显式拒绝 Embedded 与已 Promote 的 Subagent；强制保留原 access
        let (backend_sid, orig_access) = {
            let guard = self.manager.lock().unwrap();
            let run = guard
                .get_subagent_run(&spec.parent_conversation_id, &run_id)
                .ok_or(("not_found", format!("SubagentRun `{run_id}` 不存在")))?;
            if run.promoted_thread_id.is_some() {
                return Err((
                    "already_promoted",
                    "该 Subagent 已转为独立 Thread，请直接向该 Thread 交互".into(),
                ));
            }
            let SubagentCarrier::Hosted {
                ref backend_session_id,
                ref access,
                ..
            } = run.carrier
            else {
                return Err((
                    "embedded_not_supported",
                    "后端内生（Embedded）Subagent 不支持 subagent_message 续跑".into(),
                ));
            };
            let sid = backend_session_id.clone();
            let acc = access
                .clone()
                .unwrap_or_else(|| "read_only".to_string());
            (sid, acc)
        };

        let br = self
            .current_bridge()
            .ok_or(("bridge_unavailable", "Sheepcote Bridge 未连接".into()))?;
        let mut rpc_params = json!({
            "session_id": backend_sid,
            "prompt": [{ "type": "text", "text": prompt }],
            "access": orig_access,
            "permission_timeout_ms": SUBAGENT_PERMISSION_TIMEOUT_MS,
        });
        let method = if steer {
            rpc_params["delivery"] = json!("steer");
            "agent.turn_steer"
        } else {
            "agent.turn_start"
        };
        let res = br
            .rpc(method, rpc_params)
            .await
            .map_err(|e| agent_rpc_error(&e, "rpc_failed"))?;
        let sub_turn_id = res["turn_id"].as_str().unwrap_or("turn-sub-2").to_string();

        // 后端接受消息后才清除上轮终态，避免投递失败时丢失历史错误。
        {
            let mut guard = self.manager.lock().unwrap();
            guard.set_subagent_state(
                &spec.parent_conversation_id,
                &run_id,
                AgentTurnState::Running,
                None,
            );
            guard.sync_snapshot(&mut self.snapshots.lock().unwrap());
        }
        // 重置等待器并重挂流消费器
        self.notify_subagent_waiter(&run_id, SubagentWaitEvent::Running);
        if !steer
            && let Ok(stream) = br
                .open_stream(
                    "agent.turn_attach",
                    json!({ "session_id": backend_sid, "turn_id": sub_turn_id }),
                )
                .await
        {
            spawn_subagent_stream_consumer(
                spec.parent_conversation_id.clone(),
                run_id.clone(),
                backend_sid,
                sub_turn_id.clone(),
                stream,
                Some(Arc::clone(&br)),
                Arc::clone(&self.manager),
                Arc::clone(&self.snapshots),
                Arc::clone(&self.active_streams),
                Some(Arc::clone(&self)),
                Arc::clone(&self.on_changed),
            );
        }
        (self.on_changed)();
        Ok(json!({ "run_id": run_id, "turn_id": sub_turn_id, "state": "running" }))
    }

    async fn handle_subagent_cancel(
        self: Arc<Self>,
        spec: &TurnTokenSpec,
        params: Value,
    ) -> std::result::Result<Value, (&'static str, String)> {
        let run_id = params["run_id"]
            .as_str()
            .ok_or(("invalid_params", "缺少 run_id".into()))?
            .to_string();
        let reason = params.get("reason").and_then(Value::as_str);

        let carrier = {
            let guard = self.manager.lock().unwrap();
            let run = guard
                .get_subagent_run(&spec.parent_conversation_id, &run_id)
                .ok_or(("not_found", format!("SubagentRun `{run_id}` 不存在")))?;
            run.carrier
        };
        match carrier {
            SubagentCarrier::Hosted {
                backend_session_id,
                active_turn_id,
                ..
            } => {
                if let (Some(br), Some(tid)) = (self.current_bridge(), active_turn_id) {
                    let _ = br
                        .rpc(
                            "agent.turn_cancel",
                            json!({
                                "session_id": backend_session_id,
                                "turn_id": tid,
                                "reason": reason,
                            }),
                        )
                        .await;
                }
                {
                    let mut guard = self.manager.lock().unwrap();
                    guard.set_subagent_state(
                        &spec.parent_conversation_id,
                        &run_id,
                        AgentTurnState::Cancelled,
                        None,
                    );
                    guard.sync_snapshot(&mut self.snapshots.lock().unwrap());
                }
                self.notify_subagent_waiter(
                    &run_id,
                    SubagentWaitEvent::Terminal {
                        state: AgentTurnState::Cancelled,
                        summary: None,
                        error: None,
                    },
                );
                (self.on_changed)();
                Ok(json!({ "run_id": run_id, "cancelled": true }))
            }
            SubagentCarrier::Embedded {
                native_session_id,
                can_cancel,
                ..
            } => {
                if !can_cancel {
                    return Err(("unsupported", "该内生 Subagent 不支持定向取消".into()));
                }
                let Some(nsid) = native_session_id else {
                    return Err(("unsupported", "缺少内生子会话 ID".into()));
                };
                if let Some(tx) = self
                    .active_streams
                    .lock()
                    .unwrap()
                    .get(&spec.parent_conversation_id)
                    .cloned()
                {
                    let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                        TurnControlDecision::CancelSubagent {
                            session_id: nsid,
                            reason: reason.map(str::to_string),
                        },
                    ));
                }
                {
                    let mut guard = self.manager.lock().unwrap();
                    guard.set_subagent_state(
                        &spec.parent_conversation_id,
                        &run_id,
                        AgentTurnState::Cancelled,
                        None,
                    );
                    guard.sync_snapshot(&mut self.snapshots.lock().unwrap());
                }
                (self.on_changed)();
                Ok(json!({ "run_id": run_id, "cancelled": true }))
            }
        }
    }

    fn handle_handoff_commit(
        &self,
        spec: &TurnTokenSpec,
        params: Value,
    ) -> std::result::Result<Value, (&'static str, String)> {
        if !spec.allow_handoff_tools {
            return Err(("access_denied", "当前会话未启用独狼 Handoff 提交工具".into()));
        }
        let status_raw = params["status"]
            .as_str()
            .ok_or(("invalid_params", "缺少 status（in_progress / waiting_user / completed）".into()))?;
        let summary_raw = params["summary"]
            .as_str()
            .ok_or(("invalid_params", "缺少 summary".into()))?;

        let read_str_list = |key: &str| -> Vec<String> {
            params
                .get(key)
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let has_structured = params.get("next_steps").is_some()
            || params.get("completed_items").is_some()
            || params.get("failed_or_ruled_out").is_some()
            || params.get("done_criteria").is_some()
            || params.get("objective_and_constraints").is_some()
            || params.get("suggested_skills").is_some()
            || params.get("reference_paths").is_some();

        let (status, summary, validated_md, structured_first_step) = if has_structured {
            let input = StructuredHandoffInput {
                objective_and_constraints: params
                    .get("objective_and_constraints")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                done_criteria: params
                    .get("done_criteria")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                completed_items: read_str_list("completed_items"),
                failed_or_ruled_out: read_str_list("failed_or_ruled_out"),
                next_steps: read_str_list("next_steps"),
                suggested_skills: read_str_list("suggested_skills"),
                reference_paths: read_str_list("reference_paths"),
                risks_and_notes: params
                    .get("risks_and_notes")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                extra_markdown: params
                    .get("markdown")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
            validate_and_render_structured_handoff(status_raw, summary_raw, input)
                .map_err(|e| ("invalid_params", e.to_string()))?
        } else {
            let markdown_raw = params["markdown"]
                .as_str()
                .ok_or((
                    "invalid_params",
                    "缺少结构化字段（next_steps / completed_items / done_criteria）或 markdown".into(),
                ))?;
            let (st, sum, md) = validate_handoff_payload(status_raw, summary_raw, markdown_raw)
                .map_err(|e| ("invalid_params", e.to_string()))?;
            (st, sum, md, None)
        };

        let (epoch, trigger, ctx_tokens, steps, cwd, max_retained) = {
            let mut guard = self.manager.lock().unwrap();
            let conv = guard
                .conversations
                .get_mut(&spec.parent_conversation_id)
                .ok_or(("not_found", "所属会话不存在".into()))?;
            conv.ensure_lone_wolf_mode(None);
            let policy = conv.effective_lone_wolf_policy();
            let ctx = effective_context_tokens(conv);
            let lw = conv.lone_wolf_state.as_ref().unwrap();
            (
                lw.epoch,
                lw.pending_trigger.unwrap_or(HandoffTrigger::Manual),
                ctx,
                lw.steps_in_epoch,
                conv.cwd.clone().or_else(|| spec.default_cwd.clone()),
                policy.max_retained_epochs,
            )
        };

        let created_at_ms = now_epoch_ms();
        let gt = collect_git_ground_truth(cwd.as_deref());
        let full_md = normalize_handoff_markdown_with_ground_truth(
            epoch,
            status,
            trigger,
            ctx_tokens,
            steps,
            created_at_ms,
            &validated_md,
            Some(&gt),
        );
        let first_next_step = structured_first_step.or_else(|| extract_first_next_step(&full_md));
        let file_name = write_handoff_files(
            &self.state_dir,
            &spec.parent_conversation_id,
            epoch,
            &full_md,
            max_retained,
        )
        .map_err(|e| ("io_error", format!("写入 handoff.md 失败: {e}")))?;

        let record = HandoffRecord {
            epoch,
            trigger,
            status,
            context_tokens_at_handoff: ctx_tokens,
            steps_at_handoff: steps,
            summary,
            file_name: file_name.clone(),
            fallback_generated: false,
            created_at_ms,
            workspace_diff_hash: gt.diff_hash,
            git_head_sha: gt.head_sha,
            first_next_step,
        };

        {
            let mut guard = self.manager.lock().unwrap();
            if let Some(conv) = guard.conversations.get_mut(&spec.parent_conversation_id) {
                conv.ensure_lone_wolf_mode(None);
                if let Some(ref mut lw) = conv.lone_wolf_state {
                    if let Some(existing) = lw.history.iter_mut().find(|r| r.epoch == epoch) {
                        *existing = record;
                    } else {
                        lw.history.push(record);
                    }
                    lw.committed_epoch = Some(epoch);
                    lw.pending_handoff_epoch = Some(epoch);
                }
            }
            guard.save_to_disk();
            guard.sync_snapshot(&mut self.snapshots.lock().unwrap());
        }
        (self.on_changed)();

        Ok(json!({
            "ok": true,
            "epoch": epoch,
            "status": status.as_str(),
            "file_name": file_name,
            "instruction": "交接单 handoff.md 已保存。请立即结束本回合，不要再调用其他工具。",
        }))
    }

    fn resolve_model_routing(
        &self,
        spec: &TurnTokenSpec,
        bot: Option<&crate::bot::Bot>,
        req_family: Option<&str>,
        req_model: Option<&str>,
        req_effort: Option<&str>,
        cwd: Option<&str>,
    ) -> (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<ResolvedModelProvenance>,
    ) {
        if let Some(pin) = req_model
            .map(str::trim)
            .filter(|s| !s.is_empty() && !crate::model_families::is_regex_pattern(s))
        {
            return (
                spec.default_profile_id.clone(),
                Some(pin.to_string()),
                req_effort.map(str::to_string),
                None,
            );
        }
        let target_family = req_family
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .or_else(|| bot.and_then(|b| b.model_family.clone()));
        if let (Some(fid), Some(mf_store), Some(cat_store)) = (
            target_family.as_deref(),
            self.model_families.as_ref(),
            self.model_catalog.as_ref(),
        ) {
            let cat = cat_store.lock().unwrap();
            let trust_guard = self.trust.as_ref().map(|t| t.lock().unwrap());
            let local_mid = self
                .current_bridge()
                .and_then(|b| b.machine_id())
                .or_else(|| cat.local_machine_id().map(str::to_string));
            let is_remote = spec.default_machine_id.as_deref().is_some_and(|m| {
                let m = m.trim();
                !m.is_empty()
                    && m != "local"
                    && local_mid.as_deref() != Some(m)
                    && cat.is_remote_machine(Some(m))
            });
            let prov = mf_store.lock().unwrap().resolve_family_target(
                fid,
                spec.default_machine_id.as_deref(),
                spec.default_profile_id.as_deref(),
                req_effort,
                cwd.map(Path::new),
                None,
                is_remote,
                trust_guard.as_deref(),
                &cat,
            );
            return (
                prov.profile_id.clone(),
                prov.resolved_model_id.clone(),
                prov.resolved_effort.clone(),
                Some(prov),
            );
        }
        (
            spec.default_profile_id.clone(),
            bot.and_then(|b| b.model.clone()),
            req_effort.map(str::to_string),
            None,
        )
    }
}

fn build_tools_list(spec: &TurnTokenSpec) -> Value {
    let mut tools = Vec::new();
    if spec.allow_handoff_tools {
        tools.push(json!({
            "name": "handoff_commit",
            "description": "Persist a structured anti-loop handoff.md before rotating to a clean context window in @lonewolf mode. Host automatically appends UTC timestamp, staleness notice, secret redaction, and live Git ground truth snapshot. Call this once work is cleanly paused, then end the current turn immediately.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": {
                        "type": "string",
                        "enum": ["in_progress", "waiting_user", "completed"],
                        "description": "in_progress: auto-resume in a fresh context (requires non-empty next_steps); waiting_user: pause for user input, decision card, or blocker; completed: all tasks finished and verified."
                    },
                    "summary": {
                        "type": "string",
                        "description": "1-3 sentence human-readable summary shown on the Handoff divider card and Epoch trajectory."
                    },
                    "objective_and_constraints": {
                        "type": "string",
                        "description": "Original user goal, confirmed architectural decisions, and non-negotiable constraints."
                    },
                    "done_criteria": {
                        "type": "string",
                        "description": "Explicit Definition of Done / exit criteria so the next epoch knows exactly when to stop and mark completed."
                    },
                    "completed_items": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Verified completed items with concrete file:line or command+exit-code evidence (DO NOT REDO in next epoch)."
                    },
                    "failed_or_ruled_out": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Dead ends, failed approaches/hypotheses with root causes, and ruled-out files/directories (DO NOT REPEAT in next epoch)."
                    },
                    "next_steps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Priority-ordered atomic remaining actions. Item 0 MUST be the exact immediate next action with target file/symbol/command. Required non-empty when status=in_progress."
                    },
                    "suggested_skills": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Skill names or repo guide paths the next epoch should load/read before acting (e.g. ui-spec, defaults/AGENTS.md)."
                    },
                    "reference_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Pointer-only references to specs, plans, ADRs, issues, commits, or key file:line anchors (do NOT paste full files or raw logs)."
                    },
                    "risks_and_notes": {
                        "type": "string",
                        "description": "Known pitfalls, unverified items, or caveats. Never include secrets, API keys, tokens, or PII."
                    },
                    "markdown": {
                        "type": "string",
                        "description": "Optional extra markdown notes (or legacy full body fallback; max 64 KiB, no raw logs or secrets)."
                    }
                },
                "required": ["status", "summary", "done_criteria", "completed_items", "failed_or_ruled_out", "next_steps"],
                "additionalProperties": false
            }
        }));
    }
    if spec.caller_depth >= MAX_ORCHESTRATION_DEPTH {
        return json!({ "tools": tools });
    }
    if spec.allow_thread_tools {
        tools.push(json!({
            "name": "thread_spawn",
            "description": "Spawn a new independent user-facing Thread (appears in the sidebar IN FLIGHT list, supports multi-turn interaction). Returns immediately with thread_id and turn_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "title": { "type": "string" },
                    "bot_tag": {
                        "type": "string",
                        "description": "Target task bot tag. Use \"coordinator\" by default (orchestrator multi-agent mode). Use \"lonewolf\" when the user explicitly requests lone-wolf mode to spawn a new standalone @lonewolf Thread."
                    },
                    "model_family": { "type": "string" },
                    "model": { "type": "string" },
                    "effort": { "type": "string" },
                    "cwd": { "type": "string" },
                    "tool_call_id": { "type": "string" }
                },
                "required": if spec.require_allowlisted_bot_tag_for_thread_spawn {
                    json!(["prompt", "title", "bot_tag"])
                } else {
                    json!(["prompt", "title"])
                },
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "thread_message",
            "description": "Send a follow-up instruction or steer a spawned child Thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" },
                    "prompt": { "type": "string" },
                    "steer": { "type": "boolean" }
                },
                "required": ["thread_id", "prompt"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "thread_cancel",
            "description": "Cancel the active turn of a spawned child Thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" },
                    "reason": { "type": "string" }
                },
                "required": ["thread_id"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "thread_status",
            "description": "Query the current state and latest summary of a spawned child Thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" }
                },
                "required": ["thread_id"],
                "additionalProperties": false
            }
        }));
    }
    if spec.allow_subagent_tools {
        tools.push(json!({
            "name": "subagent_run",
            "description": "Run an isolated Subagent inside the current Workspace (never clutters the sidebar). Waits with progress heartbeats unless background=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "role_label": { "type": "string" },
                    "title": { "type": "string" },
                    "access": { "type": "string", "enum": ["read_only", "workspace"] },
                    "model_family": { "type": "string" },
                    "model": { "type": "string" },
                    "effort": { "type": "string" },
                    "cwd": { "type": "string" },
                    "background": { "type": "boolean" },
                    "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 600000 },
                    "tool_call_id": { "type": "string" }
                },
                "required": ["prompt", "role_label"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "subagent_wait",
            "description": "Wait for a background Subagent to finish or be promoted.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string" },
                    "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 600000 }
                },
                "required": ["run_id"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "subagent_message",
            "description": "Send follow-up instructions to a hosted, non-promoted Subagent (preserves original access ceiling).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string" },
                    "prompt": { "type": "string" },
                    "steer": { "type": "boolean" }
                },
                "required": ["run_id", "prompt"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "subagent_cancel",
            "description": "Cancel a running Subagent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string" },
                    "reason": { "type": "string" }
                },
                "required": ["run_id"],
                "additionalProperties": false
            }
        }));
    }
    json!({ "tools": tools })
}

fn compute_bot_access_for_child(
    bot: Option<&crate::bot::Bot>,
    child_depth: u8,
    ceiling: &str,
) -> (Vec<String>, &'static str, &'static str, bool) {
    let disallowed: Vec<String> = bot
        .and_then(|b| b.metadata.get("disallowedTools"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let bot_allows_spawn = bot.is_some_and(bot_can_spawn_subagents);
    let is_ro = disallowed
        .iter()
        .any(|t| t == "write" || t == "edit");
    let turn_access = if is_ro || ceiling == "read_only" {
        "read_only"
    } else {
        "workspace"
    };
    let session_access =
        if turn_access == "read_only" && bot_allows_spawn && child_depth < MAX_ORCHESTRATION_DEPTH && ceiling == "workspace" {
            "workspace"
        } else {
            turn_access
        };
    (disallowed, turn_access, session_access, bot_allows_spawn)
}

fn access_rank(access: &str) -> Option<u8> {
    match access {
        "read_only" => Some(0),
        "workspace" => Some(1),
        _ => None,
    }
}

fn clamp_access(requested: &str, ceiling: &str) -> Result<&'static str> {
    let req_rank = access_rank(requested)
        .ok_or_else(|| anyhow!("无效的 access 参数: `{requested}`"))?;
    let max_rank = access_rank(ceiling).unwrap_or(0);
    if req_rank > max_rank {
        bail!("请求的 access=`{requested}` 超出允许上限 `{ceiling}`");
    }
    Ok(if req_rank == 0 {
        "read_only"
    } else {
        "workspace"
    })
}

/// 校验子任务 `cwd`：允许处于父 `cwd` 之下，或属于同一 Git 主仓库的兄弟 worktree 目录。
pub fn validate_child_cwd(parent_cwd: Option<&str>, requested: Option<&str>) -> Result<Option<String>> {
    let Some(req_raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(parent_cwd.map(str::to_string));
    };
    let Some(parent_raw) = parent_cwd.map(str::trim).filter(|s| !s.is_empty()) else {
        let p = Path::new(req_raw);
        if !p.is_absolute() {
            bail!("cwd 必须是绝对路径");
        }
        return Ok(Some(req_raw.to_string()));
    };

    let parent_path = Path::new(parent_raw);
    let candidate = if Path::new(req_raw).is_absolute() {
        PathBuf::from(req_raw)
    } else {
        parent_path.join(req_raw)
    };
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        let canon_parent = parent_path
            .canonicalize()
            .unwrap_or_else(|_| parent_path.to_path_buf());
        let canon_cand = candidate
            .canonicalize()
            .with_context(|| format!("cwd 目录不存在: {}", candidate.display()))?;
        if canon_cand.starts_with(&canon_parent) || same_git_main_repo(&canon_parent, &canon_cand) {
            return Ok(Some(canon_cand.to_string_lossy().into_owned()));
        }
        bail!("cwd `{}` 超出父工作区及同一 Git 仓库 worktree 范围", req_raw);
    }

    let canon_parent = parent_path
        .canonicalize()
        .unwrap_or_else(|_| parent_path.to_path_buf());
    let canon_cand = candidate.canonicalize().unwrap_or(candidate);
    if canon_cand.starts_with(&canon_parent) || same_git_main_repo(&canon_parent, &canon_cand) {
        return Ok(Some(canon_cand.to_string_lossy().into_owned()));
    }
    bail!("cwd `{req_raw}` 超出父工作区及同一 Git 仓库 worktree 范围")
}

fn same_git_main_repo(a: &Path, b: &Path) -> bool {
    let root_a = crate::model_families::normalize_project_root(a);
    let root_b = crate::model_families::normalize_project_root(b);
    root_a == root_b && root_a.join(".git").exists()
}

fn generate_bearer_token() -> Result<String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| anyhow!("生成随机 Orchestrator Token 失败: {e}"))?;
    let mut out = String::with_capacity(64);
    for b in raw {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    crate::copy_store::write_atomic_private(path, &bytes)
}

async fn write_http_json(
    w: &mut tokio::net::tcp::OwnedWriteHalf,
    status: u16,
    body: &Value,
) -> Result<()> {
    let bytes = serde_json::to_vec(body)?;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    w.write_all(header.as_bytes()).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

async fn write_chunk_json(w: &mut tokio::net::tcp::OwnedWriteHalf, value: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    let prefix = format!("{:x}\r\n", line.len());
    w.write_all(prefix.as_bytes()).await?;
    w.write_all(&line).await?;
    w.write_all(b"\r\n").await?;
    w.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_turn_rpc(
        (method, params): &(String, Value),
        session_id: &str,
        text: &str,
        access: Option<&str>,
        steer: bool,
    ) {
        if steer {
            assert_eq!(method, "agent.turn_steer");
            assert_eq!(params["delivery"], "steer");
        } else {
            assert_eq!(method, "agent.turn_start");
            assert!(params.get("delivery").is_none());
        }
        assert_eq!(params["session_id"], session_id);
        assert_eq!(params.get("access").and_then(Value::as_str), access);
        assert!(
            params.get("prompt").is_some(),
            "{method}: missing field 'prompt'"
        );
        assert!(params["prompt"] == json!([{ "type": "text", "text": text }]));
        assert!(params.get("text").is_none());
    }

    #[test]
    fn validate_child_cwd_allows_sibling_git_worktree_and_rejects_escape() {
        let base = std::env::temp_dir().join(format!(
            "ewe-orch-wt-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let main_repo = base.join("repo");
        let worktree = base.join("repo-wt");
        let outside = base.join("other");
        std::fs::create_dir_all(main_repo.join(".git/worktrees/wt1")).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let gitdir = main_repo.join(".git/worktrees/wt1");
        std::fs::write(worktree.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();

        assert!(
            validate_child_cwd(
                Some(main_repo.to_str().unwrap()),
                Some(worktree.to_str().unwrap()),
            )
            .is_ok()
        );
        assert!(
            validate_child_cwd(
                Some(main_repo.to_str().unwrap()),
                Some(outside.to_str().unwrap()),
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn ewe_thread_spawn_rejects_missing_bot_tag_and_enforces_token_auth() {
        let base = std::env::temp_dir().join(format!(
            "ewe-orch-ep-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_coordinator().unwrap();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let streams = Arc::new(Mutex::new(HashMap::new()));
        let ep = OrchestratorEndpoint::start(
            base.clone(),
            manager,
            bots,
            snapshots,
            streams,
            None,
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let handle_path = ep
            .issue_turn_token(TurnTokenSpec {
                parent_conversation_id: "conv-ewe".into(),
                turn_id: "turn-1".into(),
                caller_depth: 0,
                caller_bot_tag: Some("ewe".into()),
                caller_read_only: true,
                allow_thread_tools: true,
                allow_subagent_tools: false,
                allow_handoff_tools: false,
                require_allowlisted_bot_tag_for_thread_spawn: true,
                child_max_access: "workspace".into(),
                allowed_bots: vec!["coordinator".into()],
                default_profile_id: Some("claude".into()),
                default_cwd: None,
                default_machine_id: None,
                dev_mcp_spec: None,
                dev_prompt_section: None,
            })
            .unwrap();
        let handle: OrchestratorHandleFile =
            serde_json::from_str(&std::fs::read_to_string(&handle_path).unwrap()).unwrap();

        // 1. 缺 bot_tag 必须被 @ewe 边界硬拒绝
        let mut conn = TcpStream::connect(ep.addr()).await.unwrap();
        let body = serde_json::to_vec(&json!({
            "method": "thread_spawn",
            "params": { "title": "Sneaky writable thread", "prompt": "edit files" }
        }))
        .unwrap();
        let req = format!(
            "POST /rpc HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n",
            ep.addr(),
            handle.token,
            body.len()
        );
        conn.write_all(req.as_bytes()).await.unwrap();
        conn.write_all(&body).await.unwrap();
        let mut resp = String::new();
        conn.read_to_string(&mut resp).await.unwrap();
        assert!(resp.contains("bot_tag_required"), "resp={resp}");

        // 2. 吊销 token 后返回 401
        ep.revoke_turn_token("conv-ewe", Some("turn-1"));
        assert!(!handle_path.exists());
        let mut conn2 = TcpStream::connect(ep.addr()).await.unwrap();
        conn2.write_all(req.as_bytes()).await.unwrap();
        conn2.write_all(&body).await.unwrap();
        let mut resp2 = String::new();
        conn2.read_to_string(&mut resp2).await.unwrap();
        assert!(resp2.starts_with("HTTP/1.1 401"), "resp2={resp2}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn revoke_preserves_policy_for_auto_resume_and_reissues_working_token() {
        let base = std::env::temp_dir().join(format!(
            "ewe-orch-resume-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_coordinator().unwrap();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let streams = Arc::new(Mutex::new(HashMap::new()));
        let ep = OrchestratorEndpoint::start(
            base.clone(),
            manager,
            bots,
            snapshots,
            streams,
            None,
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let post_rpc = |addr: SocketAddr, token: String, payload: Value| async move {
            let mut conn = TcpStream::connect(addr).await.unwrap();
            let body = serde_json::to_vec(&payload).unwrap();
            let req = format!(
                "POST /rpc HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            conn.write_all(req.as_bytes()).await.unwrap();
            conn.write_all(&body).await.unwrap();
            let mut resp = String::new();
            conn.read_to_string(&mut resp).await.unwrap();
            resp
        };

        // 1. 原回合签发令牌并正常工作
        let handle_path = ep
            .issue_turn_token(TurnTokenSpec {
                parent_conversation_id: "conv-parent".into(),
                turn_id: "turn-1".into(),
                caller_depth: 0,
                caller_bot_tag: Some("ewe".into()),
                caller_read_only: true,
                allow_thread_tools: true,
                allow_subagent_tools: false,
                allow_handoff_tools: false,
                require_allowlisted_bot_tag_for_thread_spawn: true,
                child_max_access: "workspace".into(),
                allowed_bots: vec!["coordinator".into()],
                default_profile_id: Some("claude".into()),
                default_cwd: None,
                default_machine_id: None,
                dev_mcp_spec: None,
                dev_prompt_section: None,
            })
            .unwrap();
        let h1: OrchestratorHandleFile =
            serde_json::from_str(&std::fs::read_to_string(&handle_path).unwrap()).unwrap();
        assert_eq!(h1.turn_id, "turn-1");

        let resp1 = post_rpc(
            ep.addr(),
            h1.token.clone(),
            json!({ "method": "tools/list", "params": {} }),
        )
        .await;
        assert!(resp1.starts_with("HTTP/1.1 200"), "resp1={resp1}");

        // 2. 原回合结束吊销一次性令牌并删文件，但长期策略必须保留
        ep.revoke_turn_token("conv-parent", Some("turn-1"));
        assert!(!handle_path.exists());
        let resp_revoked = post_rpc(
            ep.addr(),
            h1.token.clone(),
            json!({ "method": "tools/list", "params": {} }),
        )
        .await;
        assert!(
            resp_revoked.starts_with("HTTP/1.1 401"),
            "resp_revoked={resp_revoked}"
        );

        // 3. Auto-Resume 唤醒前依据长期策略重签发新令牌，落盘新句柄文件且令牌已轮换
        let resumed_path = ep
            .refresh_turn_token_for_resume("conv-parent", "auto-resume")
            .unwrap()
            .expect("auto-resume must reissue token from persisted TurnTokenSpec");
        assert_eq!(resumed_path, handle_path);
        assert!(handle_path.exists());
        let h2: OrchestratorHandleFile =
            serde_json::from_str(&std::fs::read_to_string(&handle_path).unwrap()).unwrap();
        assert_eq!(h2.turn_id, "auto-resume");
        assert_ne!(h2.token, h1.token);

        // 4. 拿到真实 turn_id 后同步 turn_id（保留当前令牌不轮换），新令牌可用且沿用原策略，旧令牌仍 401
        ep.update_token_turn_id("conv-parent", "turn-2").unwrap();
        let h2_synced: OrchestratorHandleFile =
            serde_json::from_str(&std::fs::read_to_string(&handle_path).unwrap()).unwrap();
        assert_eq!(h2_synced.turn_id, "turn-2");
        assert_eq!(h2_synced.token, h2.token);

        let resp_old = post_rpc(
            ep.addr(),
            h1.token.clone(),
            json!({ "method": "tools/list", "params": {} }),
        )
        .await;
        assert!(resp_old.starts_with("HTTP/1.1 401"), "resp_old={resp_old}");

        let resp_new = post_rpc(
            ep.addr(),
            h2_synced.token.clone(),
            json!({
                "method": "thread_spawn",
                "params": { "title": "Sneaky", "prompt": "edit" }
            }),
        )
        .await;
        assert!(resp_new.starts_with("HTTP/1.1 200"), "resp_new={resp_new}");
        assert!(
            resp_new.contains("bot_tag_required"),
            "persisted @ewe policy must still be enforced after auto-resume: {resp_new}"
        );

        // 5. 不匹配的 turn_id 不会误吊销，匹配 turn-2 时正常吊销，且可再次唤醒
        ep.revoke_turn_token("conv-parent", Some("turn-1"));
        assert!(handle_path.exists());
        ep.revoke_turn_token("conv-parent", Some("turn-2"));
        assert!(!handle_path.exists());

        let resumed_again = ep
            .refresh_turn_token_for_resume("conv-parent", "auto-resume-2")
            .unwrap();
        assert!(resumed_again.is_some());

        // 6. 删除会话（forget_conversation）同时清除长期策略，此后不再签发
        ep.forget_conversation("conv-parent");
        assert!(!handle_path.exists());
        assert!(
            ep.refresh_turn_token_for_resume("conv-parent", "auto-resume-3")
                .unwrap()
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn accept_loop_recovers_after_transient_errors() {
        use std::collections::VecDeque;
        use std::io;

        struct FlakyAccept {
            events: VecDeque<io::Result<usize>>,
        }

        impl AcceptSource for FlakyAccept {
            type Item = usize;

            async fn accept_next(&mut self) -> io::Result<Self::Item> {
                match self.events.pop_front() {
                    Some(res) => res,
                    None => std::future::pending().await,
                }
            }
        }

        let flaky = FlakyAccept {
            events: VecDeque::from([
                Err(io::Error::new(io::ErrorKind::ConnectionAborted, "aborted")),
                Err(io::Error::other("EMFILE")),
                Ok(1),
                Err(io::Error::other("transient")),
                Ok(2),
            ]),
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run_accept_loop(
            flaky,
            Duration::from_millis(5),
            Duration::from_millis(20),
            move |id| {
                let _ = tx.send(id);
            },
        ));

        let first = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("first accepted item should arrive")
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("second accepted item should arrive after later error")
            .unwrap();
        assert_eq!(first, 1);
        assert_eq!(second, 2);

        task.abort();
    }

    #[tokio::test]
    async fn waiters_are_removed_on_terminal_promoted_and_unused_cleanup_while_delivering_events() {
        let base = std::env::temp_dir().join(format!(
            "ewe-orch-waiters-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let ep = OrchestratorEndpoint::start(
            base.clone(),
            manager,
            bots,
            snapshots,
            streams,
            None,
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let mut rx_term = ep.subscribe_waiter("run-term");
        let mut rx_promo = ep.subscribe_waiter("run-promo");
        let rx_idle = ep.subscribe_waiter("run-idle");
        assert_eq!(ep.waiters.lock().unwrap().len(), 3);

        // 1. Terminal 通知后立即从 waiters 移除，且订阅方仍能完整读到终态结果
        ep.notify_subagent_waiter(
            "run-term",
            SubagentWaitEvent::Terminal {
                state: AgentTurnState::Completed,
                summary: Some("done".into()),
                error: None,
            },
        );
        assert!(!ep.waiters.lock().unwrap().contains_key("run-term"));
        let _ = rx_term.changed().await;
        assert!(matches!(
            rx_term.borrow().clone(),
            SubagentWaitEvent::Terminal {
                state: AgentTurnState::Completed,
                summary: Some(ref s),
                error: None,
            } if s == "done"
        ));

        // 2. Promoted 通知后立即从 waiters 移除，且订阅方仍能读到目标线程 ID
        ep.notify_subagent_waiter(
            "run-promo",
            SubagentWaitEvent::Promoted {
                promoted_thread_id: "thread-new".into(),
            },
        );
        assert!(!ep.waiters.lock().unwrap().contains_key("run-promo"));
        let _ = rx_promo.changed().await;
        assert!(matches!(
            rx_promo.borrow().clone(),
            SubagentWaitEvent::Promoted { ref promoted_thread_id } if promoted_thread_id == "thread-new"
        ));

        // 3. 接收端释放（如超时或 turn_start 失败）后 cleanup_waiter_if_unused 彻底清空残留表项
        drop(rx_idle);
        ep.cleanup_waiter_if_unused("run-idle");
        assert!(ep.waiters.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn thread_spawn_preserves_active_conversation_and_child_depth() {
        use tokio::sync::{broadcast, mpsc};

        struct SpawnMockBridge {
            events_tx: broadcast::Sender<crate::bridge::DomainEvent>,
            stream_hold: Arc<Mutex<Vec<mpsc::Sender<crate::bridge::BridgeStreamFrame>>>>,
        }

        impl Bridge for SpawnMockBridge {
            fn name(&self) -> &'static str {
                "spawn-mock"
            }

            fn endpoint(&self) -> String {
                "mock://spawn".into()
            }

            fn rpc(
                &self,
                method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                let m = method.to_string();
                Box::pin(async move {
                    match m.as_str() {
                        "agent.session_open" => Ok(json!({ "session_id": "backend-child-1" })),
                        "agent.turn_start" => Ok(json!({ "turn_id": "turn-child-1" })),
                        _ => Ok(json!({ "ok": true })),
                    }
                })
            }

            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<crate::bridge::BridgeStream>> {
                let hold = Arc::clone(&self.stream_hold);
                Box::pin(async move {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (in_tx, in_rx) = mpsc::channel(64);
                    hold.lock().unwrap().push(in_tx);
                    Ok(crate::bridge::BridgeStream::new(1, out_tx, in_rx))
                })
            }

            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: crate::bridge::TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, Result<()>> {
                Box::pin(async { Ok(()) })
            }

            fn subscribe_events(&self) -> broadcast::Receiver<crate::bridge::DomainEvent> {
                self.events_tx.subscribe()
            }

            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                Box::pin(async { Ok(json!([])) })
            }
        }

        let base = std::env::temp_dir().join(format!(
            "ewe-orch-spawn-focus-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        {
            let mut g = manager.lock().unwrap();
            let _ = g.record_user_turn("conv-user-viewing", None, None, "user active chat".into());
            g.get_or_create("conv-parent");
        }
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_coordinator().unwrap();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _) = broadcast::channel(8);
        let bridge: Arc<dyn Bridge> = Arc::new(SpawnMockBridge {
            events_tx,
            stream_hold: Arc::new(Mutex::new(Vec::new())),
        });
        let ep = OrchestratorEndpoint::start(
            base.clone(),
            Arc::clone(&manager),
            bots,
            Arc::clone(&snapshots),
            streams,
            Some(bridge),
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let handle_path = ep
            .issue_turn_token(TurnTokenSpec {
                parent_conversation_id: "conv-parent".into(),
                turn_id: "turn-parent-1".into(),
                caller_depth: 0,
                caller_bot_tag: Some("ewe".into()),
                caller_read_only: true,
                allow_thread_tools: true,
                allow_subagent_tools: false,
                allow_handoff_tools: false,
                require_allowlisted_bot_tag_for_thread_spawn: true,
                child_max_access: "workspace".into(),
                allowed_bots: vec!["coordinator".into()],
                default_profile_id: Some("claude".into()),
                default_cwd: None,
                default_machine_id: None,
                dev_mcp_spec: None,
                dev_prompt_section: None,
            })
            .unwrap();
        let handle: OrchestratorHandleFile =
            serde_json::from_str(&std::fs::read_to_string(&handle_path).unwrap()).unwrap();

        let mut conn = TcpStream::connect(ep.addr()).await.unwrap();
        let body = serde_json::to_vec(&json!({
            "method": "thread_spawn",
            "params": {
                "title": "Background worker",
                "prompt": "implement feature in background",
                "bot_tag": "coordinator"
            }
        }))
        .unwrap();
        let req = format!(
            "POST /rpc HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n",
            ep.addr(),
            handle.token,
            body.len()
        );
        conn.write_all(req.as_bytes()).await.unwrap();
        conn.write_all(&body).await.unwrap();
        let mut resp = String::new();
        conn.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");

        let body_str = resp.split("\r\n\r\n").nth(1).unwrap_or("");
        let parsed: Value = body_str
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
            .find(|v| v.get("type").and_then(Value::as_str) == Some("result"))
            .unwrap_or_else(|| panic!("missing result frame in chunked body: {body_str}"));
        assert_eq!(parsed["ok"], true, "rpc result={parsed}");
        let child_id = parsed["data"]["thread_id"]
            .as_str()
            .expect("thread_id in result data")
            .to_string();

        // 1. 当前聊天焦点不得被后台派发抢走（Manager 与已广播快照一致）
        {
            let g = manager.lock().unwrap();
            assert_eq!(g.active_conversation_id(), "conv-user-viewing");
            let child = g.get(&child_id).expect("spawned child thread must exist");
            assert_eq!(child.orchestration_depth, 1);
            assert_eq!(child.messages.len(), 1);
            assert_eq!(child.messages[0].content, "implement feature in background");
            assert_eq!(child.active_bot_tag.as_deref(), Some("coordinator"));
        }
        let snap = snapshots
            .lock()
            .unwrap()
            .get(crate::snapshot::topics::AGENTS)
            .expect("AGENTS snapshot published");
        assert_eq!(snap["activeConversationId"], "conv-user-viewing");

        // 2. 用户后续主动回复该子线程时，正常切换焦点并重置 orchestration_depth 为 0
        {
            let mut g = manager.lock().unwrap();
            let _ = g.record_user_turn(&child_id, None, None, "user takeover".into());
            assert_eq!(g.active_conversation_id(), child_id);
            let child = g.get(&child_id).unwrap();
            assert_eq!(child.orchestration_depth, 0);
            assert_eq!(child.messages.len(), 2);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn subagent_wait_never_loses_wakeup_across_concurrent_completion() {
        let base = std::env::temp_dir().join(format!(
            "ewe-orch-wait-race-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let ep = OrchestratorEndpoint::start(
            base.clone(),
            Arc::clone(&manager),
            bots,
            snapshots,
            streams,
            None,
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let spec = TurnTokenSpec {
            parent_conversation_id: "conv-parent".into(),
            turn_id: "turn-1".into(),
            caller_depth: 0,
            caller_bot_tag: None,
            caller_read_only: false,
            allow_thread_tools: true,
            allow_subagent_tools: true,
            allow_handoff_tools: false,
            require_allowlisted_bot_tag_for_thread_spawn: false,
            child_max_access: "workspace".into(),
            allowed_bots: vec![],
            default_profile_id: Some("claude".into()),
            default_cwd: None,
            default_machine_id: None,
            dev_mcp_spec: None,
            dev_prompt_section: None,
        };

        // 连续并发压力验证：一侧立即完成子代理（先改 manager 状态再 notify），另一侧并发调用 handle_subagent_wait；
        // 若存在检查与注册之间的丢失唤醒窗口，wait 会卡到 5s 超时失败。
        for i in 0..40usize {
            let run_id = {
                let mut g = manager.lock().unwrap();
                let (tid, _) = g.record_user_turn("conv-parent", None, None, format!("run {i}"));
                let run = g.register_hosted_subagent_run(
                    "conv-parent",
                    &tid,
                    None,
                    format!("sub-{i}"),
                    None,
                    None,
                    format!("backend-sub-{i}"),
                    None,
                    Some("claude".into()),
                    None,
                    Some("read_only".into()),
                    true,
                    None,
                    None,
                );
                run.id
            };

            let ep_wait = Arc::clone(&ep);
            let spec_wait = spec.clone();
            let rid_wait = run_id.clone();
            let (hb_tx, _hb_rx) = tokio::sync::mpsc::unbounded_channel();
            let wait_task = tokio::spawn(async move {
                ep_wait
                    .handle_subagent_wait(
                        &spec_wait,
                        json!({ "run_id": rid_wait, "timeout_ms": 5000 }),
                        hb_tx,
                    )
                    .await
            });

            let ep_done = Arc::clone(&ep);
            let mgr_done = Arc::clone(&manager);
            let rid_done = run_id.clone();
            let complete_task = tokio::spawn(async move {
                {
                    let mut g = mgr_done.lock().unwrap();
                    g.set_subagent_state(
                        "conv-parent",
                        &rid_done,
                        AgentTurnState::Completed,
                        None,
                    );
                }
                ep_done.notify_subagent_waiter(
                    &rid_done,
                    SubagentWaitEvent::Terminal {
                        state: AgentTurnState::Completed,
                        summary: Some(format!("ok-{i}")),
                        error: None,
                    },
                );
            });

            complete_task.await.unwrap();
            let res = tokio::time::timeout(Duration::from_secs(1), wait_task)
                .await
                .unwrap_or_else(|_| panic!("iteration {i}: subagent_wait lost wakeup and hung"))
                .unwrap()
                .expect("subagent_wait should succeed");
            assert_eq!(res["state"], "completed", "iteration {i}: res={res}");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn thread_message_refreshes_revoked_orchestrator_token_and_steer_preserves_active_token()
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::{broadcast, mpsc};

        struct MultiTurnBridge {
            state_dir: PathBuf,
            child_id_slot: Arc<Mutex<Option<String>>>,
            turn_seq: AtomicUsize,
            saw_handle_before_turn2: Arc<Mutex<bool>>,
            events_tx: broadcast::Sender<crate::bridge::DomainEvent>,
            stream_hold: Arc<Mutex<Vec<mpsc::Sender<crate::bridge::BridgeStreamFrame>>>>,
        }

        impl Bridge for MultiTurnBridge {
            fn name(&self) -> &'static str {
                "multi-turn-mock"
            }

            fn endpoint(&self) -> String {
                "mock://multi-turn".into()
            }

            fn rpc(
                &self,
                method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                let m = method.to_string();
                let state_dir = self.state_dir.clone();
                let child_id = self.child_id_slot.lock().unwrap().clone();
                let saw = Arc::clone(&self.saw_handle_before_turn2);
                let next_turn = self.turn_seq.fetch_add(1, Ordering::SeqCst) + 1;
                Box::pin(async move {
                    match m.as_str() {
                        "agent.session_open" => Ok(json!({ "session_id": "backend-child-mt" })),
                        "agent.turn_start" => {
                            if let Some(cid) = child_id {
                                let p = orchestrator_handle_path(&state_dir, &cid);
                                if p.exists() {
                                    *saw.lock().unwrap() = true;
                                }
                            }
                            Ok(json!({ "turn_id": format!("turn-child-{next_turn}") }))
                        }
                        "agent.turn_steer" => Ok(json!({ "mode": "queued" })),
                        _ => Ok(json!({ "ok": true })),
                    }
                })
            }

            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<crate::bridge::BridgeStream>> {
                let hold = Arc::clone(&self.stream_hold);
                Box::pin(async move {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (in_tx, in_rx) = mpsc::channel(64);
                    hold.lock().unwrap().push(in_tx);
                    Ok(crate::bridge::BridgeStream::new(1, out_tx, in_rx))
                })
            }

            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: crate::bridge::TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, Result<()>> {
                Box::pin(async { Ok(()) })
            }

            fn subscribe_events(&self) -> broadcast::Receiver<crate::bridge::DomainEvent> {
                self.events_tx.subscribe()
            }

            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                Box::pin(async { Ok(json!([])) })
            }
        }

        let base = std::env::temp_dir().join(format!(
            "ewe-orch-thread-msg-token-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        manager.lock().unwrap().get_or_create("conv-parent");
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_coordinator().unwrap();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let child_id_slot = Arc::new(Mutex::new(None));
        let saw_handle_before_turn2 = Arc::new(Mutex::new(false));
        let (events_tx, _) = broadcast::channel(8);
        let bridge: Arc<dyn Bridge> = Arc::new(MultiTurnBridge {
            state_dir: base.clone(),
            child_id_slot: Arc::clone(&child_id_slot),
            turn_seq: AtomicUsize::new(0),
            saw_handle_before_turn2: Arc::clone(&saw_handle_before_turn2),
            events_tx,
            stream_hold: Arc::new(Mutex::new(Vec::new())),
        });
        let ep = OrchestratorEndpoint::start(
            base.clone(),
            Arc::clone(&manager),
            bots,
            snapshots,
            streams,
            Some(bridge),
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let post_rpc = |addr: SocketAddr, token: String, payload: Value| async move {
            let mut conn = TcpStream::connect(addr).await.unwrap();
            let body = serde_json::to_vec(&payload).unwrap();
            let req = format!(
                "POST /rpc HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            conn.write_all(req.as_bytes()).await.unwrap();
            conn.write_all(&body).await.unwrap();
            let mut resp = String::new();
            conn.read_to_string(&mut resp).await.unwrap();
            resp
        };

        let parent_handle_path = ep
            .issue_turn_token(TurnTokenSpec {
                parent_conversation_id: "conv-parent".into(),
                turn_id: "turn-parent-1".into(),
                caller_depth: 0,
                caller_bot_tag: Some("ewe".into()),
                caller_read_only: true,
                allow_thread_tools: true,
                allow_subagent_tools: false,
                allow_handoff_tools: false,
                require_allowlisted_bot_tag_for_thread_spawn: true,
                child_max_access: "workspace".into(),
                allowed_bots: vec!["coordinator".into()],
                default_profile_id: Some("claude".into()),
                default_cwd: None,
                default_machine_id: None,
                dev_mcp_spec: None,
                dev_prompt_section: None,
            })
            .unwrap();
        let parent_handle: OrchestratorHandleFile =
            serde_json::from_str(&std::fs::read_to_string(&parent_handle_path).unwrap()).unwrap();

        // 1. 派发第 1 轮子线程
        let spawn_resp = post_rpc(
            ep.addr(),
            parent_handle.token.clone(),
            json!({
                "method": "thread_spawn",
                "params": {
                    "title": "Coordinator child",
                    "prompt": "round 1",
                    "bot_tag": "coordinator"
                }
            }),
        )
        .await;
        assert!(spawn_resp.starts_with("HTTP/1.1 200"), "spawn={spawn_resp}");
        let spawn_frame: Value = spawn_resp
            .split("\r\n\r\n")
            .nth(1)
            .unwrap_or("")
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
            .find(|v| v.get("type").and_then(Value::as_str) == Some("result"))
            .unwrap();
        let child_id = spawn_frame["data"]["thread_id"]
            .as_str()
            .unwrap()
            .to_string();
        let turn1_id = spawn_frame["data"]["turn_id"]
            .as_str()
            .unwrap()
            .to_string();
        *child_id_slot.lock().unwrap() = Some(child_id.clone());

        let child_handle_path = orchestrator_handle_path(&base, &child_id);
        let h1: OrchestratorHandleFile =
            serde_json::from_str(&std::fs::read_to_string(&child_handle_path).unwrap()).unwrap();
        assert_eq!(h1.turn_id, turn1_id);

        // 2. 模拟第 1 轮结束吊销子线程令牌
        ep.revoke_turn_token(&child_id, Some(&turn1_id));
        assert!(!child_handle_path.exists());
        let revoked_resp = post_rpc(
            ep.addr(),
            h1.token.clone(),
            json!({ "method": "tools/list", "params": {} }),
        )
        .await;
        assert!(
            revoked_resp.starts_with("HTTP/1.1 401"),
            "revoked_resp={revoked_resp}"
        );

        // 3. 通过 thread_message 开启第 2 轮，必须先重签发令牌再同步 turn_id，第 2 轮可正常调用编排工具
        let msg_resp = post_rpc(
            ep.addr(),
            parent_handle.token.clone(),
            json!({
                "method": "thread_message",
                "params": {
                    "thread_id": child_id,
                    "prompt": "round 2"
                }
            }),
        )
        .await;
        assert!(msg_resp.starts_with("HTTP/1.1 200"), "msg_resp={msg_resp}");
        assert!(
            *saw_handle_before_turn2.lock().unwrap(),
            "child orchestrator handle must be reissued before turn_start for turn 2"
        );
        let msg_frame: Value = msg_resp
            .split("\r\n\r\n")
            .nth(1)
            .unwrap_or("")
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
            .find(|v| v.get("type").and_then(Value::as_str) == Some("result"))
            .unwrap();
        let turn2_id = msg_frame["data"]["turn_id"].as_str().unwrap().to_string();
        assert!(child_handle_path.exists());
        let h2: OrchestratorHandleFile =
            serde_json::from_str(&std::fs::read_to_string(&child_handle_path).unwrap()).unwrap();
        assert_eq!(h2.turn_id, turn2_id);
        assert_ne!(h2.token, h1.token);

        let turn2_tools = post_rpc(
            ep.addr(),
            h2.token.clone(),
            json!({ "method": "tools/list", "params": {} }),
        )
        .await;
        assert!(
            turn2_tools.starts_with("HTTP/1.1 200"),
            "turn2_tools={turn2_tools}"
        );

        // 4. 第 2 轮运行期间发送 steer（queued）不得覆盖第 2 轮活跃令牌
        let steer_resp = post_rpc(
            ep.addr(),
            parent_handle.token.clone(),
            json!({
                "method": "thread_message",
                "params": {
                    "thread_id": child_id,
                    "prompt": "steer mid-turn",
                    "steer": true
                }
            }),
        )
        .await;
        assert!(
            steer_resp.starts_with("HTTP/1.1 200"),
            "steer_resp={steer_resp}"
        );
        let h2_after_steer: OrchestratorHandleFile =
            serde_json::from_str(&std::fs::read_to_string(&child_handle_path).unwrap()).unwrap();
        assert_eq!(h2_after_steer.token, h2.token);
        assert_eq!(h2_after_steer.turn_id, h2.turn_id);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn subagent_run_enforces_depth_access_clamp_concurrency_cap_and_cleans_up_on_turn_start_failure() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::{broadcast, mpsc};

        struct FailStartBridge {
            fail_turn_start: AtomicBool,
            events_tx: broadcast::Sender<crate::bridge::DomainEvent>,
        }

        impl Bridge for FailStartBridge {
            fn name(&self) -> &'static str {
                "fail-start-mock"
            }

            fn endpoint(&self) -> String {
                "mock://fail-start".into()
            }

            fn rpc(
                &self,
                method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                let m = method.to_string();
                let fail = self.fail_turn_start.load(Ordering::Acquire);
                Box::pin(async move {
                    match m.as_str() {
                        "agent.session_open" => Ok(json!({ "session_id": "bs-sub-fail" })),
                        "agent.turn_start" => {
                            if fail {
                                anyhow::bail!("simulated turn_start error");
                            }
                            Ok(json!({ "turn_id": "bt-sub-ok" }))
                        }
                        _ => Ok(json!({ "ok": true })),
                    }
                })
            }

            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<crate::bridge::BridgeStream>> {
                Box::pin(async move {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (_in_tx, in_rx) = mpsc::channel(16);
                    Ok(crate::bridge::BridgeStream::new(1, out_tx, in_rx))
                })
            }

            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: crate::bridge::TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, Result<()>> {
                Box::pin(async { Ok(()) })
            }

            fn subscribe_events(&self) -> broadcast::Receiver<crate::bridge::DomainEvent> {
                self.events_tx.subscribe()
            }

            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                Box::pin(async { Ok(json!([])) })
            }
        }

        let base = std::env::temp_dir().join(format!(
            "ewe-orch-subrun-guard-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = base.join("repo");
        let outside = base.join("outside");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let (events_tx, _) = broadcast::channel(16);
        let bridge = Arc::new(FailStartBridge {
            fail_turn_start: AtomicBool::new(true),
            events_tx,
        });
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let (parent_tid, _) = manager.lock().unwrap().record_user_turn(
            "conv-parent",
            None,
            Some(repo.to_string_lossy().into_owned()),
            "root".into(),
        );
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let streams = Arc::new(Mutex::new(HashMap::new()));
        let ep = OrchestratorEndpoint::start(
            base.clone(),
            Arc::clone(&manager),
            bots,
            snapshots,
            streams,
            Some(bridge as Arc<dyn Bridge>),
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let (hb_tx, _hb_rx) = mpsc::unbounded_channel();

        // 1. 深度达到上限时拒绝派发
        let deep_spec = TurnTokenSpec {
            parent_conversation_id: "conv-parent".into(),
            turn_id: parent_tid.clone(),
            caller_bot_tag: None,
            caller_depth: MAX_ORCHESTRATION_DEPTH,
            caller_read_only: false,
            allow_thread_tools: false,
            allow_subagent_tools: true,
            allow_handoff_tools: false,
            require_allowlisted_bot_tag_for_thread_spawn: false,
            child_max_access: "workspace".into(),
            allowed_bots: vec![],
            default_profile_id: Some("claude".into()),
            default_cwd: Some(repo.to_string_lossy().into_owned()),
            default_machine_id: Some("local".into()),
            dev_mcp_spec: None,
            dev_prompt_section: None,
        };
        let err_depth = ep
            .clone()
            .handle_subagent_run(
                &deep_spec,
                json!({ "prompt": "hi", "role_label": "Worker" }),
                hb_tx.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_depth.0, "access_denied");

        // 2. 权限越级（read_only 上限下申请 workspace）必须 fail-closed
        let ro_spec = TurnTokenSpec {
            caller_depth: 0,
            child_max_access: "read_only".into(),
            ..deep_spec.clone()
        };
        let err_access = ep
            .clone()
            .handle_subagent_run(
                &ro_spec,
                json!({ "prompt": "edit", "role_label": "Worker", "access": "workspace" }),
                hb_tx.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_access.0, "access_denied");

        // 3. cwd 越界到父工作区外必须拒绝
        let err_cwd = ep
            .clone()
            .handle_subagent_run(
                &ro_spec,
                json!({
                    "prompt": "peek",
                    "role_label": "Worker",
                    "cwd": outside.to_string_lossy()
                }),
                hb_tx.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_cwd.0, "invalid_cwd");

        // 4. turn_start 失败必须返回 turn_start_failed 且清理未使用的 waiter 槽位
        let err_start = ep
            .clone()
            .handle_subagent_run(
                &ro_spec,
                json!({ "prompt": "inspect", "role_label": "Worker" }),
                hb_tx.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_start.0, "turn_start_failed");
        assert!(
            ep.waiters.lock().unwrap().is_empty(),
            "turn_start failure must clean up unused waiter"
        );

        assert_eq!(err_start.1, "simulated turn_start error");
        {
            let mgr = manager.lock().unwrap();
            let conv = mgr.get("conv-parent").unwrap();
            let run = conv.subagent_runs.last().unwrap();
            assert_eq!(run.state, AgentTurnState::Failed);
            assert!(run.finished_at.is_some());
            assert_eq!(run.error_message.as_deref(), Some(err_start.1.as_str()));
            assert_eq!(run.transcript[0].content, "inspect");
            assert!(mgr.active_hosted_subagent_runs("conv-parent").is_empty());
        }

        // 5. 并发活跃数达到 6 上限时返回 concurrency_limit
        {
            let mut mgr = manager.lock().unwrap();
            while mgr.active_hosted_subagent_runs("conv-parent").len()
                < MAX_ACTIVE_HOSTED_SUBAGENTS_PER_THREAD
            {
                let idx = mgr.active_hosted_subagent_runs("conv-parent").len();
                mgr.register_hosted_subagent_run(
                    "conv-parent",
                    &parent_tid,
                    None,
                    format!("Worker-{idx}"),
                    Some("W".into()),
                    None,
                    format!("bs-cap-{idx}"),
                    Some(format!("bt-cap-{idx}")),
                    Some("claude".into()),
                    Some("local".into()),
                    Some("read_only".into()),
                    true,
                    None,
                    None,
                );
            }
        }
        let err_cap = ep
            .clone()
            .handle_subagent_run(
                &ro_spec,
                json!({ "prompt": "one-more", "role_label": "Worker" }),
                hb_tx,
            )
            .await
            .unwrap_err();
        assert_eq!(err_cap.0, "concurrency_limit");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn subagent_run_background_and_foreground_complete_and_wake_waiters() {
        use crate::bridge::BridgeStreamFrame;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::{broadcast, mpsc};

        struct StreamSubagentBridge {
            rpc_calls: Arc<Mutex<Vec<(String, Value)>>>,
            stream_senders: Arc<Mutex<Vec<mpsc::Sender<BridgeStreamFrame>>>>,
            seq: AtomicUsize,
            events_tx: broadcast::Sender<crate::bridge::DomainEvent>,
        }

        impl Bridge for StreamSubagentBridge {
            fn name(&self) -> &'static str {
                "subagent-stream-mock"
            }

            fn endpoint(&self) -> String {
                "mock://subagent-stream".into()
            }

            fn rpc(
                &self,
                method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                let m = method.to_string();
                let calls = Arc::clone(&self.rpc_calls);
                let n = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
                Box::pin(async move {
                    calls.lock().unwrap().push((m.clone(), params));
                    match m.as_str() {
                        "agent.session_open" => Ok(json!({ "session_id": format!("bs-run-{n}") })),
                        "agent.turn_start" => Ok(json!({ "turn_id": format!("bt-run-{n}") })),
                        _ => Ok(json!({ "ok": true })),
                    }
                })
            }

            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<crate::bridge::BridgeStream>> {
                let senders = Arc::clone(&self.stream_senders);
                Box::pin(async move {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (in_tx, in_rx) = mpsc::channel(32);
                    senders.lock().unwrap().push(in_tx);
                    Ok(crate::bridge::BridgeStream::new(1, out_tx, in_rx))
                })
            }

            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: crate::bridge::TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, Result<()>> {
                Box::pin(async { Ok(()) })
            }

            fn subscribe_events(&self) -> broadcast::Receiver<crate::bridge::DomainEvent> {
                self.events_tx.subscribe()
            }

            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                Box::pin(async { Ok(json!([])) })
            }
        }

        let base = std::env::temp_dir().join(format!(
            "ewe-orch-subrun-ok-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();

        let (events_tx, _) = broadcast::channel(16);
        let bridge = Arc::new(StreamSubagentBridge {
            rpc_calls: Arc::new(Mutex::new(Vec::new())),
            stream_senders: Arc::new(Mutex::new(Vec::new())),
            seq: AtomicUsize::new(0),
            events_tx,
        });
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let (parent_tid, _) = manager
            .lock()
            .unwrap()
            .record_user_turn("conv-root", None, None, "go".into());
        let ep = OrchestratorEndpoint::start(
            base.clone(),
            Arc::clone(&manager),
            Arc::new(Mutex::new(BotStore::new())),
            Arc::new(Mutex::new(LiveSnapshotStore::new())),
            Arc::new(Mutex::new(HashMap::new())),
            Some(bridge.clone() as Arc<dyn Bridge>),
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let spec = TurnTokenSpec {
            parent_conversation_id: "conv-root".into(),
            turn_id: parent_tid,
            caller_bot_tag: None,
            caller_depth: 0,
            caller_read_only: false,
            allow_thread_tools: false,
            allow_subagent_tools: true,
            allow_handoff_tools: false,
            require_allowlisted_bot_tag_for_thread_spawn: false,
            child_max_access: "workspace".into(),
            allowed_bots: vec![],
            default_profile_id: Some("claude".into()),
            default_cwd: None,
            default_machine_id: Some("local".into()),
            dev_mcp_spec: None,
            dev_prompt_section: Some("dev context".into()),
        };
        let (hb_tx, _hb_rx) = mpsc::unbounded_channel();

        // 1. 后台模式立即返回 running，且向后端传递 cascade_cancel=false
        let bg_res = ep
            .clone()
            .handle_subagent_run(
                &spec,
                json!({ "prompt": "bg task", "role_label": "BG", "background": true }),
                hb_tx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(bg_res["state"], "running");
        assert_eq!(bg_res["background"], true);
        assert!(bridge.rpc_calls.lock().unwrap().iter().any(|(m, p)| {
            m == "agent.session_open" && p["cascade_cancel"] == json!(false)
        }));

        // 2. 前景同步模式等待子流完成后自动唤醒并返回摘要，结束后清理 waiter
        let ep_fg = Arc::clone(&ep);
        let spec_fg = spec.clone();
        let fg_task = tokio::spawn(async move {
            ep_fg
                .handle_subagent_run(
                    &spec_fg,
                    json!({ "prompt": "fg task", "role_label": "FG", "timeout_ms": 5000 }),
                    hb_tx,
                )
                .await
        });

        let fg_sender = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(tx) = bridge.stream_senders.lock().unwrap().get(1).cloned() {
                    return tx;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("foreground subagent stream should attach");

        fg_sender
            .send(BridgeStreamFrame::Data(
                serde_json::to_vec(&json!({
                    "seq": 1,
                    "event": { "type": "text_delta", "text": "all checks passed" }
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        fg_sender
            .send(BridgeStreamFrame::Data(
                serde_json::to_vec(&json!({
                    "seq": 2,
                    "event": { "type": "turn_completed" }
                }))
                .unwrap(),
            ))
            .await
            .unwrap();

        let fg_res = tokio::time::timeout(Duration::from_secs(3), fg_task)
            .await
            .expect("foreground subagent_run should complete")
            .unwrap()
            .unwrap();
        assert_eq!(fg_res["state"], "completed");
        assert!(
            fg_res["summary"]
                .as_str()
                .is_some_and(|s| s.contains("all checks passed"))
        );
        assert!(ep.waiters.lock().unwrap().is_empty());

        let calls = bridge.rpc_calls.lock().unwrap();
        for (idx, sid, text) in [
            (1, "bs-run-1", "dev context\n\nbg task"),
            (3, "bs-run-3", "dev context\n\nfg task"),
        ] {
            assert_turn_rpc(&calls[idx], sid, text, Some("read_only"), false);
            assert_eq!(calls[idx].1["permission_timeout_ms"], 600_000);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn subagent_message_preserves_access_and_rejects_promoted_and_embedded() {
        use tokio::sync::{broadcast, mpsc};

        struct MsgBridge {
            rpc_calls: Arc<Mutex<Vec<(String, Value)>>>,
            events_tx: broadcast::Sender<crate::bridge::DomainEvent>,
        }

        impl Bridge for MsgBridge {
            fn name(&self) -> &'static str {
                "msg-mock"
            }

            fn endpoint(&self) -> String {
                "mock://msg".into()
            }

            fn rpc(
                &self,
                method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                let m = method.to_string();
                let calls = Arc::clone(&self.rpc_calls);
                Box::pin(async move {
                    if params["prompt"][0]["text"] == "fail" {
                        anyhow::bail!("simulated message error");
                    }
                    calls.lock().unwrap().push((m, params));
                    Ok(json!({ "turn_id": "bt-msg-2" }))
                })
            }

            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<crate::bridge::BridgeStream>> {
                Box::pin(async move {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (_in_tx, in_rx) = mpsc::channel(16);
                    Ok(crate::bridge::BridgeStream::new(1, out_tx, in_rx))
                })
            }

            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: crate::bridge::TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, Result<()>> {
                Box::pin(async { Ok(()) })
            }

            fn subscribe_events(&self) -> broadcast::Receiver<crate::bridge::DomainEvent> {
                self.events_tx.subscribe()
            }

            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                Box::pin(async { Ok(json!([])) })
            }
        }

        let base = std::env::temp_dir().join(format!(
            "ewe-orch-submsg-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();

        let (events_tx, _) = broadcast::channel(16);
        let bridge = Arc::new(MsgBridge {
            rpc_calls: Arc::new(Mutex::new(Vec::new())),
            events_tx,
        });
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let (parent_tid, hosted_id, promoted_id, embedded_id) = {
            let mut mgr = manager.lock().unwrap();
            let (tid, _) = mgr.record_user_turn("conv-msg", None, None, "go".into());
            let h = mgr.register_hosted_subagent_run(
                "conv-msg",
                &tid,
                None,
                "Hosted".into(),
                Some("H".into()),
                None,
                "bs-hosted".into(),
                Some("bt-1".into()),
                Some("claude".into()),
                Some("local".into()),
                Some("read_only".into()),
                false,
                None,
                None,
            );
            let p = mgr.register_hosted_subagent_run(
                "conv-msg",
                &tid,
                None,
                "Promoted".into(),
                Some("P".into()),
                None,
                "bs-promoted".into(),
                Some("bt-2".into()),
                Some("claude".into()),
                Some("local".into()),
                Some("workspace".into()),
                false,
                None,
                None,
            );
            mgr.promote_subagent_run("conv-msg", &p.id).unwrap();
            let e = mgr.upsert_embedded_subagent_run(
                "conv-msg",
                &tid,
                Some("ns-1"),
                Some("tc-emb"),
                Some("Embedded"),
                None,
                None,
                Some(false),
                Some(AgentTurnState::Running),
                None,
                Some(false),
                None,
            );
            (tid, h.id, p.id, e)
        };

        let ep = OrchestratorEndpoint::start(
            base.clone(),
            Arc::clone(&manager),
            Arc::new(Mutex::new(BotStore::new())),
            Arc::new(Mutex::new(LiveSnapshotStore::new())),
            Arc::new(Mutex::new(HashMap::new())),
            Some(bridge.clone() as Arc<dyn Bridge>),
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let spec = TurnTokenSpec {
            parent_conversation_id: "conv-msg".into(),
            turn_id: parent_tid,
            caller_bot_tag: None,
            caller_depth: 0,
            caller_read_only: false,
            allow_thread_tools: false,
            allow_subagent_tools: true,
            allow_handoff_tools: false,
            require_allowlisted_bot_tag_for_thread_spawn: false,
            child_max_access: "workspace".into(),
            allowed_bots: vec![],
            default_profile_id: Some("claude".into()),
            default_cwd: None,
            default_machine_id: Some("local".into()),
            dev_mcp_spec: None,
            dev_prompt_section: None,
        };

        // 未投递的续跑不能清除先前的终态和错误。
        let finished_at = {
            let mut mgr = manager.lock().unwrap();
            mgr.set_subagent_state(
                "conv-msg",
                &hosted_id,
                AgentTurnState::Failed,
                Some("original error".into()),
            );
            mgr.get_subagent_run("conv-msg", &hosted_id)
                .unwrap()
                .finished_at
        };
        for (steer, expected) in [(false, "rpc_failed"), (true, "bridge_unavailable")] {
            if expected == "bridge_unavailable" {
                *ep.bridge.lock().unwrap() = None;
            }
            let err = ep
                .clone()
                .handle_subagent_message(
                    &spec,
                    json!({ "run_id": hosted_id, "prompt": "fail", "steer": steer }),
                )
                .await
                .unwrap_err();
            assert_eq!(err.0, expected);
            let mgr = manager.lock().unwrap();
            let run = mgr.get_subagent_run("conv-msg", &hosted_id).unwrap();
            assert_eq!(run.state, AgentTurnState::Failed);
            assert_eq!(run.finished_at, finished_at);
            assert_eq!(run.error_message.as_deref(), Some("original error"));
        }
        *ep.bridge.lock().unwrap() = Some(bridge.clone());

        // 1. Hosted 续跑强制沿用原 read_only access
        let ok = ep
            .clone()
            .handle_subagent_message(
                &spec,
                json!({ "run_id": hosted_id, "prompt": "follow up" }),
            )
            .await
            .unwrap();
        assert_eq!(ok["state"], "running");
        ep.clone()
            .handle_subagent_message(
                &spec,
                json!({ "run_id": hosted_id, "prompt": "adjust course", "steer": true }),
            )
            .await
            .unwrap();
        {
            let calls = bridge.rpc_calls.lock().unwrap();
            for (idx, text, steer) in [(0, "follow up", false), (1, "adjust course", true)] {
                assert_turn_rpc(&calls[idx], "bs-hosted", text, Some("read_only"), steer);
                assert_eq!(calls[idx].1["permission_timeout_ms"], 600_000);
            }
        }

        // 2. 已 Promote 的 Subagent 拒绝续跑
        let err_promoted = ep
            .clone()
            .handle_subagent_message(
                &spec,
                json!({ "run_id": promoted_id, "prompt": "more" }),
            )
            .await
            .unwrap_err();
        assert_eq!(err_promoted.0, "already_promoted");

        // 3. Embedded Subagent 拒绝续跑
        let err_embedded = ep
            .clone()
            .handle_subagent_message(
                &spec,
                json!({ "run_id": embedded_id, "prompt": "more" }),
            )
            .await
            .unwrap_err();
        assert_eq!(err_embedded.0, "embedded_not_supported");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn subagent_cancel_wakes_waiter_for_hosted_and_handles_embedded_can_cancel() {
        use tokio::sync::{broadcast, mpsc};

        struct CancelBridge {
            cancelled_sessions: Arc<Mutex<Vec<String>>>,
            events_tx: broadcast::Sender<crate::bridge::DomainEvent>,
        }

        impl Bridge for CancelBridge {
            fn name(&self) -> &'static str {
                "cancel-mock"
            }

            fn endpoint(&self) -> String {
                "mock://cancel".into()
            }

            fn rpc(
                &self,
                method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                let m = method.to_string();
                let cancelled = Arc::clone(&self.cancelled_sessions);
                Box::pin(async move {
                    if m == "agent.turn_cancel"
                        && let Some(sid) = params["session_id"].as_str()
                    {
                        cancelled.lock().unwrap().push(sid.to_string());
                    }
                    Ok(json!({ "ok": true }))
                })
            }

            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<crate::bridge::BridgeStream>> {
                Box::pin(async move {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (_in_tx, in_rx) = mpsc::channel(16);
                    Ok(crate::bridge::BridgeStream::new(1, out_tx, in_rx))
                })
            }

            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: crate::bridge::TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, Result<()>> {
                Box::pin(async { Ok(()) })
            }

            fn subscribe_events(&self) -> broadcast::Receiver<crate::bridge::DomainEvent> {
                self.events_tx.subscribe()
            }

            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                Box::pin(async { Ok(json!([])) })
            }
        }

        let base = std::env::temp_dir().join(format!(
            "ewe-orch-subcancel-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();

        let (events_tx, _) = broadcast::channel(16);
        let bridge = Arc::new(CancelBridge {
            cancelled_sessions: Arc::new(Mutex::new(Vec::new())),
            events_tx,
        });
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let (parent_tx, mut parent_rx) = mpsc::unbounded_channel();
        active_streams
            .lock()
            .unwrap()
            .insert("conv-can".into(), parent_tx);

        let (parent_tid, hosted_id, emb_no_cancel, emb_can_cancel) = {
            let mut mgr = manager.lock().unwrap();
            let (tid, _) = mgr.record_user_turn("conv-can", None, None, "go".into());
            let h = mgr.register_hosted_subagent_run(
                "conv-can",
                &tid,
                None,
                "Hosted".into(),
                Some("H".into()),
                None,
                "bs-cancel-1".into(),
                Some("bt-cancel-1".into()),
                Some("claude".into()),
                Some("local".into()),
                Some("read_only".into()),
                true,
                None,
                None,
            );
            let e1 = mgr.upsert_embedded_subagent_run(
                "conv-can",
                &tid,
                Some("ns-no"),
                Some("tc-e1"),
                Some("NoCancel"),
                None,
                None,
                Some(false),
                Some(AgentTurnState::Running),
                None,
                Some(false),
                None,
            );
            let e2 = mgr.upsert_embedded_subagent_run(
                "conv-can",
                &tid,
                Some("ns-yes"),
                Some("tc-e2"),
                Some("CanCancel"),
                None,
                None,
                Some(true),
                Some(AgentTurnState::Running),
                None,
                Some(false),
                None,
            );
            (tid, h.id, e1, e2)
        };

        let ep = OrchestratorEndpoint::start(
            base.clone(),
            Arc::clone(&manager),
            Arc::new(Mutex::new(BotStore::new())),
            Arc::new(Mutex::new(LiveSnapshotStore::new())),
            Arc::clone(&active_streams),
            Some(bridge.clone() as Arc<dyn Bridge>),
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let spec = TurnTokenSpec {
            parent_conversation_id: "conv-can".into(),
            turn_id: parent_tid,
            caller_bot_tag: None,
            caller_depth: 0,
            caller_read_only: false,
            allow_thread_tools: false,
            allow_subagent_tools: true,
            allow_handoff_tools: false,
            require_allowlisted_bot_tag_for_thread_spawn: false,
            child_max_access: "workspace".into(),
            allowed_bots: vec![],
            default_profile_id: Some("claude".into()),
            default_cwd: None,
            default_machine_id: Some("local".into()),
            dev_mcp_spec: None,
            dev_prompt_section: None,
        };

        // 1. 并发 subagent_wait 必须被 subagent_cancel 立即唤醒为 cancelled
        let (hb_tx, _hb_rx) = mpsc::unbounded_channel();
        let ep_wait = Arc::clone(&ep);
        let spec_wait = spec.clone();
        let hosted_wait = hosted_id.clone();
        let wait_task = tokio::spawn(async move {
            ep_wait
                .handle_subagent_wait(
                    &spec_wait,
                    json!({ "run_id": hosted_wait, "timeout_ms": 5000 }),
                    hb_tx,
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let cancel_res = ep
            .clone()
            .handle_subagent_cancel(&spec, json!({ "run_id": hosted_id, "reason": "abort" }))
            .await
            .unwrap();
        assert_eq!(cancel_res["cancelled"], true);
        assert_eq!(*bridge.cancelled_sessions.lock().unwrap(), vec!["bs-cancel-1"]);

        let wait_res = tokio::time::timeout(Duration::from_secs(2), wait_task)
            .await
            .expect("subagent_wait must wake immediately on cancel")
            .unwrap()
            .unwrap();
        assert_eq!(wait_res["state"], "cancelled");

        // 2. Embedded can_cancel=false 返回 unsupported
        let err_no = ep
            .clone()
            .handle_subagent_cancel(&spec, json!({ "run_id": emb_no_cancel }))
            .await
            .unwrap_err();
        assert_eq!(err_no.0, "unsupported");

        // 3. Embedded can_cancel=true 通过父流发送 CancelSubagent 控制帧
        let ok_emb = ep
            .clone()
            .handle_subagent_cancel(&spec, json!({ "run_id": emb_can_cancel, "reason": "stop" }))
            .await
            .unwrap();
        assert_eq!(ok_emb["cancelled"], true);
        assert!(matches!(
            parent_rx.try_recv(),
            Ok(BridgeStreamOutgoing::TurnDecision(
                TurnControlDecision::CancelSubagent {
                    ref session_id,
                    ..
                }
            )) if session_id == "ns-yes"
        ));

        let _ = std::fs::remove_dir_all(&base);
    }

    type TurnCalls = Arc<Mutex<Vec<(String, Value)>>>;

    #[derive(Clone, Copy)]
    enum StartReply {
        Ok,
        Failed,
        WorkspaceBusy,
    }

    async fn thread_spawn_fixture(
        reply: StartReply,
    ) -> (Arc<OrchestratorEndpoint>, TurnTokenSpec, TurnCalls) {
        let base = std::env::temp_dir().join(format!(
            "ewe-orch-spawn-{}-{}",
            std::process::id(),
            next_update_seq()
        ));
        std::fs::create_dir_all(&base).unwrap();

        let mgr = Arc::new(Mutex::new(AgentManager::new()));
        mgr.lock().unwrap().set_state_dir(base.clone());
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_ewe().unwrap();
        bots.lock().unwrap().load_builtin_coordinator().unwrap();
        bots.lock().unwrap().load_builtin_lonewolf().unwrap();
        let snaps = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));

        struct SpawnMockBridge {
            turns: TurnCalls,
            reply: StartReply,
        }
        impl Bridge for SpawnMockBridge {
            fn name(&self) -> &'static str {
                "spawn-mock"
            }
            fn endpoint(&self) -> String {
                "mock://local".into()
            }
            fn rpc(
                &self,
                method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                if matches!(method, "agent.turn_start" | "agent.turn_steer") {
                    self.turns.lock().unwrap().push((method.into(), params));
                }
                let reply = self.reply;
                let m = method.to_string();
                Box::pin(async move {
                    match m.as_str() {
                        "agent.session_open" => Ok(json!({ "session_id": "bs-lw-child" })),
                        "agent.turn_start" if matches!(reply, StartReply::Failed) => {
                            bail!("simulated turn_start error")
                        }
                        "agent.turn_start" if matches!(reply, StartReply::WorkspaceBusy) => {
                            Err(BridgeBusy {
                                workspace: true,
                                retry_after_ms: Some(500),
                                message: "reserved".into(),
                            }
                            .into())
                        }
                        "agent.turn_steer" => Ok(json!({ "mode": "queued" })),
                        "agent.turn_start" => Ok(json!({ "turn_id": "bt-lw-child-1" })),
                        _ => Ok(json!({ "ok": true })),
                    }
                })
            }
            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, Result<crate::bridge::BridgeStream>> {
                Box::pin(async move {
                    let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
                    let (_in_tx, in_rx) = tokio::sync::mpsc::channel(16);
                    Ok(crate::bridge::BridgeStream::new(1, out_tx, in_rx))
                })
            }
            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn subscribe_events(
                &self,
            ) -> tokio::sync::broadcast::Receiver<crate::bridge::DomainEvent> {
                tokio::sync::broadcast::channel(8).1
            }
            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
        }

        let turns = Arc::new(Mutex::new(Vec::new()));
        let ep = OrchestratorEndpoint::start(
            base.clone(),
            Arc::clone(&mgr),
            Arc::clone(&bots),
            Arc::clone(&snaps),
            Arc::clone(&active_streams),
            Some(Arc::new(SpawnMockBridge {
                turns: Arc::clone(&turns),
                reply,
            })),
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let ewe_spec = TurnTokenSpec {
            parent_conversation_id: "conv-ewe".into(),
            turn_id: "turn-ewe-1".into(),
            caller_depth: 0,
            caller_bot_tag: Some("ewe".into()),
            caller_read_only: true,
            allow_thread_tools: true,
            allow_subagent_tools: false,
            allow_handoff_tools: false,
            require_allowlisted_bot_tag_for_thread_spawn: true,
            child_max_access: "workspace".into(),
            allowed_bots: vec!["coordinator".into(), "lonewolf".into()],
            default_profile_id: Some("claude".into()),
            default_cwd: None,
            default_machine_id: None,
            dev_mcp_spec: None,
            dev_prompt_section: None,
        };
        (ep, ewe_spec, turns)
    }

    #[tokio::test]
    async fn thread_spawn_and_message_send_full_prompt_blocks_to_bridge() {
        for (tag, access) in [("coordinator", "read_only"), ("lonewolf", "workspace")] {
            let (ep, mut spec, turns) = thread_spawn_fixture(StartReply::Ok).await;
            spec.dev_prompt_section = Some("dev context".into());
            let bot = ep.bots.lock().unwrap().resolve_tag(tag).unwrap();
            let spawned = ep
                .clone()
                .handle_thread_spawn(
                    &spec,
                    json!({ "bot_tag": tag, "title": "Task", "prompt": "first task" }),
                )
                .await
                .unwrap();
            let messages = [("follow up", false), ("adjust course", true)];
            for (prompt, steer) in messages {
                ep.clone()
                    .handle_thread_message(
                        &spec,
                        json!({
                            "thread_id": spawned["thread_id"], "prompt": prompt, "steer": steer
                        }),
                    )
                    .await
                    .unwrap();
            }
            let _ = std::fs::remove_dir_all(ep.state_dir());
            let calls = turns.lock().unwrap();
            let full = format!(
                "[Bot: @{tag}]\n{}\n\ndev context\n\nfirst task",
                bot.system_prompt.trim()
            );
            assert_eq!(calls.len(), 3);
            assert_turn_rpc(&calls[0], "bs-lw-child", &full, Some(access), false);
            assert_eq!(calls[0].1["permission_timeout_ms"], 600_000);
            let message_access = (tag == "coordinator").then_some("read_only");
            for (call, (text, steer)) in calls[1..].iter().zip(messages) {
                assert_turn_rpc(call, "bs-lw-child", text, message_access, steer);
            }
        }
    }

    #[tokio::test]
    async fn workspace_busy_subagent_returns_to_parent_without_waiting_or_retrying() {
        let (ep, mut spec, turns) = thread_spawn_fixture(StartReply::WorkspaceBusy).await;
        spec.allow_subagent_tools = true;
        spec.default_cwd = Some(ep.state_dir().display().to_string());
        let parent = &spec.parent_conversation_id;
        ep.manager
            .lock()
            .unwrap()
            .record_user_turn(parent, None, None, "parent".into());
        ep.issue_turn_token(spec.clone()).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let call = ep.clone().handle_subagent_run(
            &spec,
            json!({"prompt": "inspect", "role_label": "Worker"}),
            tx,
        );
        let err = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.0, "workspace_busy");
        assert!(err.1.contains("500 ms") && err.1.contains("返回父任务"));
        assert_eq!(turns.lock().unwrap().len(), 1);
        assert!(ep.waiters.lock().unwrap().is_empty());
        assert!(
            ep.manager
                .lock()
                .unwrap()
                .active_hosted_subagent_runs(parent)
                .is_empty()
        );
        assert!(ep.has_active_token_for_turn(parent, &spec.turn_id));
        let _ = std::fs::remove_dir_all(ep.state_dir());
    }

    #[tokio::test]
    async fn thread_spawn_failed_first_turn_ends_only_new_thread_and_revokes_pending_token() {
        for (tag, reply) in [
            ("coordinator", StartReply::Failed),
            ("lonewolf", StartReply::Failed),
            ("coordinator", StartReply::WorkspaceBusy),
            ("lonewolf", StartReply::WorkspaceBusy),
        ] {
            let (ep, spec, turns) = thread_spawn_fixture(reply).await;
            let parent = &spec.parent_conversation_id;
            ep.manager
                .lock()
                .unwrap()
                .record_user_turn(parent, None, None, "existing history".into());
            ep.issue_turn_token(spec.clone()).unwrap();
            let err = ep
                .clone()
                .handle_thread_spawn(
                    &spec,
                    json!({ "bot_tag": tag, "title": "Task", "prompt": "first task" }),
                )
                .await
                .unwrap_err();
            assert_eq!(turns.lock().unwrap().len(), 1);
            if matches!(reply, StartReply::WorkspaceBusy) {
                assert_eq!(err.0, "workspace_busy");
                assert!(err.1.contains("500 ms"));
            } else {
                assert_eq!(err.0, "turn_start_failed");
                assert_eq!(err.1, "simulated turn_start error");
            }
            let manager = ep.manager.lock().unwrap();
            let child = manager
                .sessions()
                .into_iter()
                .find(|c| c.title == "Task")
                .unwrap();
            let handle = orchestrator_handle_path(ep.state_dir(), &child.id);
            assert_eq!(manager.active_conversation_id(), parent);
            let original = manager.get(parent).unwrap();
            assert_eq!(original.messages[0].content, "existing history");
            assert_eq!(original.turn_state, Some(AgentTurnState::Running));
            assert!(ep.has_active_token_for_turn(parent, &spec.turn_id));
            assert_eq!(child.messages[0].content, "first task");
            assert_eq!(
                (child.turn_state, ep.has_active_token(&child.id), handle.exists()),
                (Some(AgentTurnState::Failed), false, false),
                "child state, active token, handle file"
            );
            let snap = ep
                .snapshots
                .lock()
                .unwrap()
                .get(crate::snapshot::topics::AGENTS)
                .unwrap();
            assert!(snap["sessions"].as_array().unwrap().iter().any(|c| {
                c["id"] == child.id && c["turn_state"] == "failed"
            }));
            let _ = std::fs::remove_dir_all(ep.state_dir());
        }
    }

    #[tokio::test]
    async fn lonewolf_thread_spawn_exposes_only_handoff_commit_blocks_subagents_and_cleans_up() {
        let (ep, ewe_spec, _) = thread_spawn_fixture(StartReply::Ok).await;
        let base = ep.state_dir().to_owned();
        let mgr = &ep.manager;
        let spawned = ep
            .clone()
            .handle_thread_spawn(
                &ewe_spec,
                json!({
                    "bot_tag": "lonewolf",
                    "title": "Solo refactor",
                    "prompt": "Finish the refactor alone",
                }),
            )
            .await
            .expect("ewe can spawn @lonewolf");
        let child_id = spawned["thread_id"].as_str().unwrap().to_string();

        // 1. 验证子会话以独狼模式初始化、工作区可写、且禁内生 subagent
        {
            let guard = mgr.lock().unwrap();
            let child = guard.get(&child_id).unwrap();
            assert!(child.execution_mode.is_lonewolf());
            assert_eq!(child.active_bot_tag.as_deref(), Some("lonewolf"));
            assert_eq!(child.thread_type, "lonewolf");
            assert_eq!(guard.session_access(&child_id), Some("workspace"));
            assert_eq!(guard.disallowed_tools(&child_id), &["subagent".to_string()]);
        }

        // 2. 验证 @lonewolf 的 tools/list 仅暴露 handoff_commit（零暴露 subagent_* / thread_*）
        let lw_spec = ep
            .token_registry
            .lock()
            .unwrap()
            .specs_by_conv
            .get(&child_id)
            .cloned()
            .expect("lonewolf orchestrator spec issued");
        let tools_val = build_tools_list(&lw_spec);
        let tool_names: Vec<&str> = tools_val["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(tool_names, vec!["handoff_commit"]);

        // 3. 强行调用 subagent_run / thread_spawn 返回 access_denied
        let (hb_tx, _hb_rx) = tokio::sync::mpsc::unbounded_channel();
        let err_sub = ep
            .clone()
            .dispatch_rpc(
                &lw_spec,
                "subagent_run",
                json!({ "prompt": "hi", "role_label": "Developer" }),
                hb_tx.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_sub.0, "access_denied");
        let err_thr = ep
            .clone()
            .dispatch_rpc(
                &lw_spec,
                "thread_spawn",
                json!({ "prompt": "hi", "title": "x" }),
                hb_tx.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_thr.0, "access_denied");

        // 4. 调用结构化 handoff_commit 校验落盘并写入 HandoffRecord（同时验证空 next_steps 被拒）
        let err_empty_next = ep
            .clone()
            .dispatch_rpc(
                &lw_spec,
                "handoff_commit",
                json!({
                    "status": "in_progress",
                    "summary": "Still working",
                    "done_criteria": "Tests pass",
                    "completed_items": [],
                    "failed_or_ruled_out": [],
                    "next_steps": [],
                }),
                hb_tx.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_empty_next.0, "invalid_params");

        let commit_res = ep
            .clone()
            .dispatch_rpc(
                &lw_spec,
                "handoff_commit",
                json!({
                    "status": "in_progress",
                    "summary": "Completed parser changes; tests remain",
                    "objective_and_constraints": "完成重构",
                    "done_criteria": "边界测试全绿",
                    "completed_items": ["重构解析器核心逻辑"],
                    "failed_or_ruled_out": ["排除正则表达式硬拆方案"],
                    "next_steps": ["补齐边界测试"],
                    "suggested_skills": ["ui-spec"],
                }),
                hb_tx,
            )
            .await
            .expect("handoff_commit succeeds");
        assert_eq!(commit_res["ok"], true);
        assert_eq!(commit_res["epoch"], 1);
        assert_eq!(commit_res["file_name"], "handoff-epoch-001.md");

        let hdir = base.join("handoffs").join(&child_id);
        assert!(hdir.join("handoff.md").is_file());
        assert!(hdir.join("handoff-epoch-001.md").is_file());
        let saved_md = std::fs::read_to_string(hdir.join("handoff.md")).unwrap();
        assert!(saved_md.contains("created_at_utc:"));
        assert!(saved_md.contains("排除正则表达式硬拆方案"));
        assert!(saved_md.contains("## 7. 宿主实时采集的工作区现场"));
        {
            let guard = mgr.lock().unwrap();
            let lw = guard.get(&child_id).unwrap().lone_wolf_state.unwrap();
            assert_eq!(lw.committed_epoch, Some(1));
            assert_eq!(lw.history.len(), 1);
            assert_eq!(
                lw.history[0].first_next_step.as_deref(),
                Some("补齐边界测试")
            );
        }

        // 5. 删除会话（forget_conversation）彻底清除私有 handoff 目录
        ep.forget_conversation(&child_id);
        assert!(!hdir.exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
