//! 受控子代理编排 stdio MCP（JSON-RPC 2.0）服务端进程。
//! 仅供根会话（含 `@ewe`）通过 `ewe subagent mcp` 派发、等待、续写与取消 A 类 Sheepcote 托管子会话：
//! - 父会话拓扑（`parent_session_id` / `parent_turn_id` / `runtime_dir`）只从宿主写入的 0600 上下文文件读取，绝不信任工具参数伪造；
//! - 每次 `wait` / `message` / `cancel` 均通过 `agent.session_list(parent_session_id)` 校验归属，防止跨会话越权；
//! - 不初始化 UI、AppContext 或 Worker，直接复用本机 Sheepcote Worker LocalIpc。

use anyhow::{Context, Result, anyhow, bail};
use ewe_core::agent::{
    MAX_SUBAGENT_DEPTH, SubagentBotPreset, SubagentMcpContext, subagent_mcp_context_path,
    subagent_mcp_server_spec, write_subagent_mcp_context,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

static SPAWN_CTX_SEQ: AtomicU64 = AtomicU64::new(1);

const MAX_LINE: usize = 256 * 1024;
const DEFAULT_PROTOCOL: &str = "2024-11-05";
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 120_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 600_000;
const WAIT_POLL_INTERVAL_MS: u64 = 200;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) trait SubagentRpcClient: Send + Sync {
    fn call_rpc<'a>(
        &'a self,
        runtime_dir: &'a Path,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, Result<Value>>;
}

// shortcut: 当前直连本机 Sheepcote Worker LocalIpc（MCP 进程运行在父会话所在 Worker 机器上）；若未来需在纯远端 Cloud 无本机 Worker 场景运行，再改为经 ewe 宿主代理转发。
#[cfg(feature = "bridge-sheepcote")]
struct LocalWorkerClient {
    inner: ewe_bridges::sheepcote::transport::LocalWorkerRpcClient,
}

#[cfg(feature = "bridge-sheepcote")]
impl LocalWorkerClient {
    fn new() -> Self {
        Self {
            inner: ewe_bridges::sheepcote::transport::LocalWorkerRpcClient::new(
                "ewe-subagent-mcp",
            ),
        }
    }
}

#[cfg(feature = "bridge-sheepcote")]
impl SubagentRpcClient for LocalWorkerClient {
    fn call_rpc<'a>(
        &'a self,
        runtime_dir: &'a Path,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move { self.inner.call_rpc(runtime_dir, method, params).await })
    }
}

struct ServerState {
    context_path: PathBuf,
    rpc: Arc<dyn SubagentRpcClient>,
    latest_turns: Mutex<HashMap<String, String>>,
    child_turn_access: Mutex<HashMap<String, String>>,
}

impl ServerState {
    fn new(context_path: PathBuf, rpc: Arc<dyn SubagentRpcClient>) -> Self {
        Self {
            context_path,
            rpc,
            latest_turns: Mutex::new(HashMap::new()),
            child_turn_access: Mutex::new(HashMap::new()),
        }
    }

    fn load_context(&self) -> Result<SubagentMcpContext> {
        let raw = std::fs::read_to_string(&self.context_path).with_context(|| {
            format!(
                "读取子代理编排上下文失败: {}",
                self.context_path.display()
            )
        })?;
        let ctx: SubagentMcpContext =
            serde_json::from_str(&raw).context("解析子代理编排上下文 JSON 失败")?;
        if let Some(ref sid) = ctx.parent_session_id {
            let canonical = subagent_mcp_context_path(&ctx.runtime_dir, sid);
            if canonical != self.context_path
                && let Ok(canon_raw) = std::fs::read_to_string(&canonical)
                && let Ok(canon_ctx) = serde_json::from_str::<SubagentMcpContext>(&canon_raw)
            {
                return Ok(canon_ctx);
            }
        }
        Ok(ctx)
    }

    fn remember_turn(&self, child_session_id: &str, turn_id: &str) {
        self.latest_turns
            .lock()
            .unwrap()
            .insert(child_session_id.to_string(), turn_id.to_string());
    }

    fn known_turn(&self, child_session_id: &str) -> Option<String> {
        self.latest_turns
            .lock()
            .unwrap()
            .get(child_session_id)
            .cloned()
    }

    fn remember_turn_access(&self, child_session_id: &str, access: &str) {
        self.child_turn_access
            .lock()
            .unwrap()
            .insert(child_session_id.to_string(), access.to_string());
    }

    fn known_turn_access(&self, child_session_id: &str) -> Option<String> {
        self.child_turn_access
            .lock()
            .unwrap()
            .get(child_session_id)
            .cloned()
    }
}

fn tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "subagent_spawn",
                "description": "Spawn a Sheepcote-hosted child agent session under the current parent session and start its first turn. Returns immediately with child_session_id and child_turn_id.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "prompt": { "type": "string", "description": "Initial task instructions for the subagent." },
                        "bot_tag": { "type": "string", "description": "Optional host-vetted Bot tag (e.g. 'coordinator') to launch a specialized read-only orchestrator session." },
                        "title": { "type": "string", "description": "Optional concise task title shown on the sidebar card (especially when spawning 'coordinator')." },
                        "role_label": { "type": "string", "description": "Short role badge displayed in the sidebar (e.g. Explorer, Planner, Designer, Developer, Reviewer)." },
                        "profile_id": { "type": "string", "description": "Optional agent profile override; defaults to the parent session profile." },
                        "cwd": { "type": "string", "description": "Optional working directory inside the parent workspace." },
                        "access": { "type": "string", "enum": ["read_only", "workspace"], "description": "Optional turn access level. Read-only orchestrators (e.g. 'coordinator') always execute their own turns in read_only mode, while delegating workspace turns to execution subagents within the host-issued child_max_access ceiling." },
                        "model": { "type": "string", "description": "Optional explicit raw model ID override (highest priority)." },
                        "model_family": { "type": "string", "description": "Optional model family alias (e.g. 'fast', 'coding', 'design', 'review', 'coordinator') resolved against host settings." },
                        "effort": { "type": "string", "description": "Optional reasoning effort override." },
                        "tool_call_id": { "type": "string", "description": "Optional parent tool call ID for explicit UI step linking." }
                    },
                    "required": ["prompt"],
                    "additionalProperties": false
                }
            },
            {
                "name": "subagent_wait",
                "description": "Wait for a hosted child subagent turn to reach a terminal state (completed, failed, cancelled) or return immediately if it is waiting_permission.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "child_session_id": { "type": "string", "description": "Child session ID returned by subagent_spawn." },
                        "turn_id": { "type": "string", "description": "Optional child turn ID; defaults to the child's latest turn." },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 600000, "description": "Wait timeout in milliseconds (default 120000, max 600000)." }
                    },
                    "required": ["child_session_id"],
                    "additionalProperties": false
                }
            },
            {
                "name": "subagent_message",
                "description": "Send a follow-up prompt (or steer a running turn) to an existing hosted child subagent owned by the current parent session.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "child_session_id": { "type": "string", "description": "Child session ID returned by subagent_spawn." },
                        "prompt": { "type": "string", "description": "Follow-up or steering message for the child subagent." },
                        "steer": { "type": "boolean", "description": "If true, deliver via agent.turn_steer instead of starting a new turn." }
                    },
                    "required": ["child_session_id", "prompt"],
                    "additionalProperties": false
                }
            },
            {
                "name": "subagent_cancel",
                "description": "Cancel the active turn of a hosted child subagent owned by the current parent session.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "child_session_id": { "type": "string", "description": "Child session ID returned by subagent_spawn." },
                        "turn_id": { "type": "string", "description": "Optional child turn ID; defaults to the child's latest active turn." },
                        "reason": { "type": "string", "description": "Optional cancellation reason." }
                    },
                    "required": ["child_session_id"],
                    "additionalProperties": false
                }
            }
        ]
    })
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_err(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn tool_result(payload: Value, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": payload.to_string()}],
        "isError": is_error,
    })
}

fn tool_err(kind: &str, message: impl Into<String>) -> Value {
    tool_result(
        json!({
            "error": {
                "kind": kind,
                "message": message.into(),
            }
        }),
        true,
    )
}

fn access_rank(access: &str) -> Option<u8> {
    match access {
        "read_only" => Some(0),
        "workspace" => Some(1),
        _ => None,
    }
}

fn sanitize_session_filename(session_id: &str) -> String {
    let safe: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        "session".to_string()
    } else {
        safe
    }
}

fn child_turn_access_path(runtime_dir: &Path, child_session_id: &str) -> PathBuf {
    let safe = sanitize_session_filename(child_session_id);
    runtime_dir
        .join("ewe-subagent-ctx")
        .join(format!("turn-access-{safe}.json"))
}

fn persist_child_turn_access(
    runtime_dir: &Path,
    child_session_id: &str,
    access: &str,
) -> Result<()> {
    let path = child_turn_access_path(runtime_dir, child_session_id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let seq = SPAWN_CTX_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
    let bytes = serde_json::to_vec(&json!({ "turn_access": access }))?;
    std::fs::write(&tmp, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

fn load_persisted_child_turn_access(runtime_dir: &Path, child_session_id: &str) -> Option<String> {
    let path = child_turn_access_path(runtime_dir, child_session_id);
    let raw = std::fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let acc = val.get("turn_access")?.as_str()?.trim();
    access_rank(acc).map(|_| acc.to_string())
}

fn preset_forces_readonly(preset: &SubagentBotPreset) -> bool {
    preset.disallowed_tools.iter().any(|t| {
        let norm = t.trim();
        norm.eq_ignore_ascii_case("write") || norm.eq_ignore_ascii_case("edit")
    })
}

fn parse_bot_tag_from_role_label(role_label: &str) -> Option<String> {
    let trimmed = role_label.trim();
    let rest = trimmed.strip_prefix('@')?;
    let tag_part = if let Some((l, _)) = rest.split_once(" · ") {
        l.trim()
    } else if let Some((l, _)) = rest.split_once(": ") {
        l.trim()
    } else {
        rest.trim()
    };
    let tag = tag_part.trim_start_matches('@').trim();
    (!tag.is_empty()).then(|| tag.to_string())
}

fn resolve_message_turn_access(
    state: &ServerState,
    ctx: &SubagentMcpContext,
    child_session_id: &str,
    sess_rec: &Value,
) -> Option<String> {
    if let Some(acc) = state.known_turn_access(child_session_id) {
        return Some(acc);
    }
    if let Some(acc) = load_persisted_child_turn_access(&ctx.runtime_dir, child_session_id) {
        state.remember_turn_access(child_session_id, &acc);
        return Some(acc);
    }
    if let Some(tag) = sess_rec
        .get("role_label")
        .and_then(Value::as_str)
        .and_then(parse_bot_tag_from_role_label)
    {
        let matched_readonly = ctx.allowed_bots.iter().any(|b| {
            b.tag.trim_start_matches('@').eq_ignore_ascii_case(&tag) && preset_forces_readonly(b)
        });
        if matched_readonly {
            state.remember_turn_access(child_session_id, "read_only");
            return Some("read_only".to_string());
        }
    }
    if ctx.access.as_deref() == Some("read_only") {
        return Some("read_only".to_string());
    }
    None
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 校验并解析子代理工作目录：若父会话存在 `default_cwd`，禁止子代理越界逃逸到父工作区之外。
fn resolve_child_cwd(parent_cwd: Option<&str>, requested: Option<&str>) -> Result<Option<String>> {
    let Some(req_raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(parent_cwd.map(str::to_string));
    };
    let Some(parent_raw) = parent_cwd.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Some(req_raw.to_string()));
    };
    let parent_path = Path::new(parent_raw);
    let candidate = if Path::new(req_raw).is_absolute() {
        PathBuf::from(req_raw)
    } else {
        parent_path.join(req_raw)
    };
    let parent_norm = std::fs::canonicalize(parent_path).unwrap_or_else(|_| normalize_lexical(parent_path));
    let cand_norm = std::fs::canonicalize(&candidate).unwrap_or_else(|_| normalize_lexical(&candidate));
    if !cand_norm.starts_with(&parent_norm) {
        bail!(
            "child cwd `{}` escapes parent workspace `{}`",
            cand_norm.display(),
            parent_norm.display()
        );
    }
    Ok(Some(cand_norm.to_string_lossy().into_owned()))
}

fn require_parent_session_id(ctx: &SubagentMcpContext) -> Result<String> {
    ctx.parent_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("parent session is not bound yet"))
}

/// 校验 `child_session_id` 属于当前 `parent_session_id`，并返回对应的 session 记录 JSON。
async fn verify_child_ownership(
    state: &ServerState,
    ctx: &SubagentMcpContext,
    parent_session_id: &str,
    child_session_id: &str,
) -> Result<Value> {
    let list_val = state
        .rpc
        .call_rpc(
            &ctx.runtime_dir,
            "agent.session_list",
            json!({ "parent_session_id": parent_session_id }),
        )
        .await?;
    let items = list_val
        .get("sessions")
        .or_else(|| list_val.get("items"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("agent.session_list returned unexpected payload"))?;
    items
        .iter()
        .find(|s| s.get("session_id").and_then(Value::as_str) == Some(child_session_id))
        .cloned()
        .ok_or_else(|| {
            anyhow!("child session `{child_session_id}` does not belong to current parent session")
        })
}

async fn handle_spawn(state: &ServerState, args: &Map<String, Value>) -> Value {
    let allowed = [
        "prompt",
        "bot_tag",
        "title",
        "role_label",
        "profile_id",
        "cwd",
        "access",
        "model",
        "model_family",
        "effort",
        "tool_call_id",
    ];
    if args.keys().any(|k| !allowed.contains(&k.as_str())) {
        return tool_err("invalid_params", "unexpected argument in subagent_spawn");
    }
    let Some(prompt) = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return tool_err("invalid_params", "`prompt` must be a non-empty string");
    };
    let opt_str = |key: &str| -> std::result::Result<Option<String>, Value> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => {
                let t = s.trim();
                Ok((!t.is_empty()).then(|| t.to_string()))
            }
            Some(_) => Err(tool_err("invalid_params", format!("`{key}` must be a string"))),
        }
    };
    let bot_tag_raw = match opt_str("bot_tag") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let title = match opt_str("title") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let role_label = match opt_str("role_label") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let profile_override = match opt_str("profile_id") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let cwd_override = match opt_str("cwd") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let access_override = match opt_str("access") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let model = match opt_str("model") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let model_family_arg = match opt_str("model_family") {
        Ok(v) => v.map(|s| s.to_ascii_lowercase()),
        Err(e) => return e,
    };
    let effort = match opt_str("effort") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let tool_call_id = match opt_str("tool_call_id") {
        Ok(v) => v,
        Err(e) => return e,
    };

    let ctx = match state.load_context() {
        Ok(c) => c,
        Err(err) => return tool_err("context_unavailable", err.to_string()),
    };
    let parent_session_id = match require_parent_session_id(&ctx) {
        Ok(id) => id,
        Err(err) => return tool_err("parent_session_not_ready", err.to_string()),
    };

    let max_depth = if ctx.max_depth == 0 {
        MAX_SUBAGENT_DEPTH
    } else {
        ctx.max_depth
    };
    if ctx.depth >= max_depth {
        return tool_err(
            "permission_denied",
            format!("maximum subagent nesting depth ({max_depth}) reached"),
        );
    }
    let next_depth = ctx.depth.saturating_add(1);

    let resolved_bot: Option<&SubagentBotPreset> = if let Some(ref raw_tag) = bot_tag_raw {
        let needle = raw_tag.trim().trim_start_matches('@');
        let Some(preset) = ctx
            .allowed_bots
            .iter()
            .find(|b| b.tag.trim_start_matches('@').eq_ignore_ascii_case(needle))
        else {
            return tool_err(
                "invalid_params",
                format!("bot_tag `{raw_tag}` is not available for this session at depth {}", ctx.depth),
            );
        };
        if preset.can_spawn_subagents && next_depth >= max_depth {
            return tool_err(
                "permission_denied",
                format!("cannot nest orchestrator `@{}` beyond max depth {max_depth}", preset.tag),
            );
        }
        Some(preset)
    } else {
        None
    };

    // 回合权限与会话权限分离裁定：
    // - `effective_turn_access` 决定子会话自身执行回合时的 `agent.turn_start` / `agent.turn_steer` 权限；
    // - `effective_session_access` 决定 `agent.session_open` 的会话级上限（允许只读编排者 `@coordinator`
    //   打开 `workspace` 级会话以向下派发可写执行子会话而不触发 Sheepcote `-32003`，但自身回合永远锁定 `read_only`）。
    let bot_forces_readonly = resolved_bot.is_some_and(preset_forces_readonly);
    let child_is_orchestrator =
        resolved_bot.is_some_and(|b| b.can_spawn_subagents) && next_depth < max_depth;
    let coordinator_leaf_delegation =
        resolved_bot.is_none() && ctx.depth > 0 && ctx.allowed_bots.is_empty();

    let turn_access_ceiling: Option<&str> = if bot_forces_readonly {
        Some("read_only")
    } else if resolved_bot.is_some_and(|b| b.allow_workspace_access)
        && ctx.child_max_access.is_some()
    {
        ctx.child_max_access.as_deref()
    } else if coordinator_leaf_delegation && ctx.child_max_access.is_some() {
        ctx.child_max_access.as_deref()
    } else {
        ctx.access.as_deref()
    };

    if let Some(ref req_acc) = access_override {
        let Some(req_rank) = access_rank(req_acc) else {
            return tool_err("invalid_params", "`access` must be `read_only` or `workspace`");
        };
        let ceil_rank = turn_access_ceiling.and_then(access_rank).unwrap_or(0);
        if req_rank > ceil_rank {
            return tool_err(
                "permission_denied",
                format!(
                    "requested access `{req_acc}` exceeds allowed access ceiling `{}`",
                    turn_access_ceiling.unwrap_or("read_only")
                ),
            );
        }
    }

    let effective_turn_access: Option<String> = if let Some(acc) = access_override {
        Some(acc)
    } else if bot_forces_readonly {
        Some("read_only".to_string())
    } else if turn_access_ceiling == Some("workspace")
        && (resolved_bot.is_some_and(|b| b.allow_workspace_access) || coordinator_leaf_delegation)
    {
        Some("workspace".to_string())
    } else {
        ctx.access.clone()
    };

    let effective_session_access: Option<String> = if child_is_orchestrator
        && (ctx.child_max_access.as_deref() == Some("workspace")
            || ctx.access.as_deref() == Some("workspace"))
    {
        Some("workspace".to_string())
    } else {
        effective_turn_access.clone()
    };

    let resolved_cwd = match resolve_child_cwd(ctx.default_cwd.as_deref(), cwd_override.as_deref()) {
        Ok(v) => v,
        Err(err) => return tool_err("permission_denied", err.to_string()),
    };

    // 优先读取宿主热更新的共享家族解析快照（使已运行的 depth-1 @coordinator 即时生效最新 settings.json），
    // 失败时回退至 SubagentMcpContext 内联快照。
    let live_families = ctx
        .families_snapshot_path
        .as_deref()
        .and_then(|p| ewe_core::model_families::read_subagent_families_snapshot(p).ok())
        .unwrap_or_else(|| ctx.resolved_families.clone());

    let bot_pin = resolved_bot.and_then(|b| b.pinned_model.clone());
    let bot_family = resolved_bot.and_then(|b| b.model_family.clone());
    let bot_effort = resolved_bot.and_then(|b| b.effort.clone());

    let mut family_profile: Option<String> = None;
    let mut resolved_model: Option<String> = None;
    let resolved_effort: Option<String>;

    if let Some(m) = model
        .as_ref()
        .filter(|s| !ewe_core::model_families::is_regex_pattern(s))
    {
        resolved_model = Some(m.clone());
        resolved_effort = effort.clone().or(bot_effort);
    } else if let Some(ref fid) = model_family_arg {
        let entry = live_families
            .get(fid)
            .or_else(|| live_families.get("default"));
        if let Some(prov) = entry {
            family_profile = prov.profile_id.clone();
            resolved_model = prov
                .resolved_model_id
                .clone()
                .filter(|s| !ewe_core::model_families::is_regex_pattern(s));
            resolved_effort = effort
                .clone()
                .or(bot_effort)
                .or_else(|| prov.resolved_effort.clone());
        } else {
            resolved_effort = effort.clone().or(bot_effort);
        }
    } else if let Some(pin) = bot_pin
        .as_ref()
        .filter(|s| !ewe_core::model_families::is_regex_pattern(s))
    {
        resolved_model = Some(pin.clone());
        resolved_effort = effort.clone().or(bot_effort);
    } else if let Some(ref fid) = bot_family {
        let entry = live_families
            .get(fid)
            .or_else(|| live_families.get("default"));
        if let Some(prov) = entry {
            family_profile = prov.profile_id.clone();
            resolved_model = prov
                .resolved_model_id
                .clone()
                .filter(|s| !ewe_core::model_families::is_regex_pattern(s));
            resolved_effort = effort
                .clone()
                .or(bot_effort)
                .or_else(|| prov.resolved_effort.clone());
        } else {
            resolved_effort = effort.clone().or(bot_effort);
        }
    } else {
        resolved_effort = effort.clone().or(bot_effort);
    }

    let Some(profile_id) = profile_override
        .or(family_profile)
        .or_else(|| ctx.default_profile_id.clone())
    else {
        return tool_err("invalid_params", "missing `profile_id` and parent has no default profile");
    };

    let encoded_role_label: Option<String> = if let Some(bot) = resolved_bot {
        match title.as_deref() {
            Some(t) => Some(format!("@{} · {}", bot.tag, t)),
            None => Some(format!("@{}", bot.tag)),
        }
    } else {
        role_label.clone().or(title.clone())
    };

    // 按需为子会话构造受控 MCP 列表：
    // 1) 仅当目标 Bot 允许继续编排且未达深度上限（如 `@coordinator` at depth=1 < 2）时，注入子级 `ewe-subagent` MCP；
    // 2) 若父会话持有已授权的 `ewe-devtools` MCP，将其透传给子会话以便预览/诊断/截图验收。
    let mut child_mcp_servers: Vec<Value> = Vec::new();
    let child_subagent_ctx_info = if child_is_orchestrator {
        let seq = SPAWN_CTX_SEQ.fetch_add(1, Ordering::Relaxed);
        let ctx_id = format!("spawn-{}-{seq}", std::process::id());
        let child_ctx_path = subagent_mcp_context_path(&ctx.runtime_dir, &ctx_id);
        let child_ctx = SubagentMcpContext {
            runtime_dir: ctx.runtime_dir.clone(),
            parent_conversation_id: ctx_id,
            parent_session_id: None,
            parent_turn_id: None,
            default_profile_id: Some(profile_id.clone()),
            default_cwd: resolved_cwd.clone().or_else(|| ctx.default_cwd.clone()),
            access: effective_turn_access.clone(),
            depth: next_depth,
            max_depth,
            child_max_access: if effective_session_access.as_deref() == Some("workspace") {
                Some("workspace".to_string())
            } else {
                None
            },
            allowed_bots: Vec::new(),
            dev_mcp_spec: ctx.dev_mcp_spec.clone(),
            dev_prompt_section: ctx.dev_prompt_section.clone(),
            resolved_families: live_families.clone(),
            families_snapshot_path: ctx.families_snapshot_path.clone(),
        };
        match write_subagent_mcp_context(&child_ctx_path, &child_ctx) {
            Ok(()) => {
                if let Some(spec) = subagent_mcp_server_spec(&child_ctx_path) {
                    child_mcp_servers.push(spec);
                }
                Some((child_ctx_path, child_ctx))
            }
            Err(err) => {
                return tool_err(
                    "spawn_failed",
                    format!("failed to write child subagent context: {err}"),
                );
            }
        }
    } else {
        None
    };
    if let Some(ref dev_spec) = ctx.dev_mcp_spec {
        child_mcp_servers.push(dev_spec.clone());
    }

    let mut open_params = json!({
        "profile_id": profile_id,
        "parent_session_id": parent_session_id,
    });
    if let Some(ref ptid) = ctx.parent_turn_id {
        open_params["parent_turn_id"] = json!(ptid);
    }
    if let Some(ref ptc) = tool_call_id {
        open_params["parent_tool_call_id"] = json!(ptc);
    }
    if let Some(ref role) = encoded_role_label {
        open_params["role_label"] = json!(role);
    }
    if let Some(ref cwd) = resolved_cwd {
        open_params["cwd"] = json!(cwd);
    }
    if let Some(ref acc) = effective_session_access {
        open_params["access"] = json!(acc);
    }
    if let Some(ref m) = resolved_model {
        open_params["model"] = json!(m);
    }

    let open_val = if !child_mcp_servers.is_empty() {
        let mut with_mcp = open_params.clone();
        with_mcp["mcp_servers"] = json!(child_mcp_servers);
        match state
            .rpc
            .call_rpc(&ctx.runtime_dir, "agent.session_open", with_mcp)
            .await
        {
            Ok(v) => v,
            Err(mcp_err) => {
                eprintln!(
                    "[ewe-subagent-mcp] agent.session_open with mcp_servers failed, falling back without MCP: {mcp_err}"
                );
                match state
                    .rpc
                    .call_rpc(&ctx.runtime_dir, "agent.session_open", open_params)
                    .await
                {
                    Ok(v) => v,
                    Err(err) => {
                        return tool_err(
                            "spawn_failed",
                            format!("agent.session_open failed: {err}"),
                        );
                    }
                }
            }
        }
    } else {
        match state
            .rpc
            .call_rpc(&ctx.runtime_dir, "agent.session_open", open_params)
            .await
        {
            Ok(v) => v,
            Err(err) => return tool_err("spawn_failed", format!("agent.session_open failed: {err}")),
        }
    };
    let Some(child_session_id) = open_val
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return tool_err("spawn_failed", "agent.session_open response missing session_id");
    };

    if let Some(ref acc) = effective_turn_access {
        state.remember_turn_access(&child_session_id, acc);
        let _ = persist_child_turn_access(&ctx.runtime_dir, &child_session_id, acc);
    }

    if let Some((ref child_ctx_path, ref child_ctx)) = child_subagent_ctx_info {
        let mut updated = child_ctx.clone();
        updated.parent_conversation_id = child_session_id.clone();
        updated.parent_session_id = Some(child_session_id.clone());
        let _ = write_subagent_mcp_context(child_ctx_path, &updated);
    }

    let mut prompt_sections: Vec<String> = Vec::new();
    if let Some(bot) = resolved_bot
        && !bot.system_prompt.trim().is_empty()
    {
        prompt_sections.push(format!("[Bot: @{}]\n{}", bot.tag, bot.system_prompt.trim()));
    }
    if let Some(ref dev_section) = ctx.dev_prompt_section
        && !dev_section.trim().is_empty()
    {
        prompt_sections.push(dev_section.trim().to_string());
    }
    prompt_sections.push(prompt.to_string());
    let final_prompt = prompt_sections.join("\n\n");

    let mut start_params = json!({
        "session_id": child_session_id,
        "prompt": [{ "type": "text", "text": final_prompt }],
    });
    if let Some(ref acc) = effective_turn_access {
        start_params["access"] = json!(acc);
    }
    if let Some(ref m) = resolved_model {
        start_params["model"] = json!(m);
    }
    if let Some(ref e) = resolved_effort {
        start_params["effort"] = json!(e);
    }

    let start_val = match state
        .rpc
        .call_rpc(&ctx.runtime_dir, "agent.turn_start", start_params)
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return tool_err(
                "turn_start_failed",
                format!("child session `{child_session_id}` opened but turn_start failed: {err}"),
            );
        }
    };
    let Some(child_turn_id) = start_val
        .get("turn_id")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return tool_err("turn_start_failed", "agent.turn_start response missing turn_id");
    };
    state.remember_turn(&child_session_id, &child_turn_id);

    if let Some((ref child_ctx_path, ref child_ctx)) = child_subagent_ctx_info {
        let mut updated = child_ctx.clone();
        updated.parent_conversation_id = child_session_id.clone();
        updated.parent_session_id = Some(child_session_id.clone());
        updated.parent_turn_id = Some(child_turn_id.clone());
        let _ = write_subagent_mcp_context(child_ctx_path, &updated);
    }

    tool_result(
        json!({
            "child_session_id": child_session_id,
            "child_turn_id": child_turn_id,
            "role_label": encoded_role_label,
            "bot_tag": resolved_bot.map(|b| b.tag.as_str()),
            "depth": next_depth,
            "state": "running",
        }),
        false,
    )
}

async fn handle_wait(state: &ServerState, args: &Map<String, Value>) -> Value {
    let allowed = ["child_session_id", "turn_id", "timeout_ms"];
    if args.keys().any(|k| !allowed.contains(&k.as_str())) {
        return tool_err("invalid_params", "unexpected argument in subagent_wait");
    }
    let Some(child_session_id) = args
        .get("child_session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return tool_err("invalid_params", "`child_session_id` must be a non-empty string");
    };
    let explicit_turn_id = match args.get("turn_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(_) => return tool_err("invalid_params", "`turn_id` must be a non-empty string"),
    };
    let timeout_ms = match args.get("timeout_ms") {
        None | Some(Value::Null) => DEFAULT_WAIT_TIMEOUT_MS,
        Some(v) => match v.as_u64() {
            Some(ms) if (100..=MAX_WAIT_TIMEOUT_MS).contains(&ms) => ms,
            _ => {
                return tool_err(
                    "invalid_params",
                    format!("`timeout_ms` must be an integer in 100..={MAX_WAIT_TIMEOUT_MS}"),
                );
            }
        },
    };

    let ctx = match state.load_context() {
        Ok(c) => c,
        Err(err) => return tool_err("context_unavailable", err.to_string()),
    };
    let parent_session_id = match require_parent_session_id(&ctx) {
        Ok(id) => id,
        Err(err) => return tool_err("parent_session_not_ready", err.to_string()),
    };
    let sess_rec = match verify_child_ownership(state, &ctx, &parent_session_id, child_session_id).await {
        Ok(rec) => rec,
        Err(err) => return tool_err("permission_denied", err.to_string()),
    };

    let Some(turn_id) = explicit_turn_id
        .or_else(|| state.known_turn(child_session_id))
        .or_else(|| {
            sess_rec
                .get("active_turn_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
    else {
        return tool_err(
            "turn_not_found",
            "unable to determine `turn_id` for child session; pass `turn_id` explicitly",
        );
    };

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let turn_val = match state
            .rpc
            .call_rpc(
                &ctx.runtime_dir,
                "agent.turn_get",
                json!({ "session_id": child_session_id, "turn_id": turn_id }),
            )
            .await
        {
            Ok(v) => v,
            Err(err) => return tool_err("wait_failed", format!("agent.turn_get failed: {err}")),
        };
        let st = turn_val
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("running");
        match st {
            "completed" | "failed" | "cancelled" => {
                return tool_result(
                    json!({
                        "child_session_id": child_session_id,
                        "child_turn_id": turn_id,
                        "state": st,
                        "final_text": turn_val.get("final_text").cloned().unwrap_or(Value::Null),
                        "stop_reason": turn_val.get("stop_reason").cloned().unwrap_or(Value::Null),
                        "error": turn_val.get("error").cloned().unwrap_or(Value::Null),
                        "timed_out": false,
                    }),
                    st == "failed",
                );
            }
            "waiting_permission" => {
                return tool_result(
                    json!({
                        "child_session_id": child_session_id,
                        "child_turn_id": turn_id,
                        "state": "waiting_permission",
                        "waiting_permission": true,
                        "timed_out": false,
                    }),
                    false,
                );
            }
            _ => {
                if Instant::now() >= deadline {
                    return tool_result(
                        json!({
                            "child_session_id": child_session_id,
                            "child_turn_id": turn_id,
                            "state": st,
                            "timed_out": true,
                        }),
                        false,
                    );
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                tokio::time::sleep(remaining.min(Duration::from_millis(WAIT_POLL_INTERVAL_MS))).await;
            }
        }
    }
}

async fn handle_message(state: &ServerState, args: &Map<String, Value>) -> Value {
    let allowed = ["child_session_id", "prompt", "steer"];
    if args.keys().any(|k| !allowed.contains(&k.as_str())) {
        return tool_err("invalid_params", "unexpected argument in subagent_message");
    }
    let Some(child_session_id) = args
        .get("child_session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return tool_err("invalid_params", "`child_session_id` must be a non-empty string");
    };
    let Some(prompt) = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return tool_err("invalid_params", "`prompt` must be a non-empty string");
    };
    let steer = match args.get("steer") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return tool_err("invalid_params", "`steer` must be a boolean"),
    };

    let ctx = match state.load_context() {
        Ok(c) => c,
        Err(err) => return tool_err("context_unavailable", err.to_string()),
    };
    let parent_session_id = match require_parent_session_id(&ctx) {
        Ok(id) => id,
        Err(err) => return tool_err("parent_session_not_ready", err.to_string()),
    };
    let sess_rec = match verify_child_ownership(state, &ctx, &parent_session_id, child_session_id).await {
        Ok(rec) => rec,
        Err(err) => return tool_err("permission_denied", err.to_string()),
    };

    let (method, mut params) = if steer {
        (
            "agent.turn_steer",
            json!({
                "session_id": child_session_id,
                "prompt": [{ "type": "text", "text": prompt }],
                "delivery": "steer",
            }),
        )
    } else {
        (
            "agent.turn_start",
            json!({
                "session_id": child_session_id,
                "prompt": [{ "type": "text", "text": prompt }],
            }),
        )
    };
    if let Some(acc) = resolve_message_turn_access(state, &ctx, child_session_id, &sess_rec) {
        params["access"] = json!(acc);
    }

    let val = match state.rpc.call_rpc(&ctx.runtime_dir, method, params).await {
        Ok(v) => v,
        Err(err) => return tool_err("message_failed", format!("{method} failed: {err}")),
    };
    let child_turn_id = val
        .get("turn_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(ref tid) = child_turn_id {
        state.remember_turn(child_session_id, tid);
    }
    tool_result(
        json!({
            "child_session_id": child_session_id,
            "child_turn_id": child_turn_id,
            "mode": val.get("mode").cloned().unwrap_or_else(|| json!("started")),
            "state": "running",
        }),
        false,
    )
}

async fn handle_cancel(state: &ServerState, args: &Map<String, Value>) -> Value {
    let allowed = ["child_session_id", "turn_id", "reason"];
    if args.keys().any(|k| !allowed.contains(&k.as_str())) {
        return tool_err("invalid_params", "unexpected argument in subagent_cancel");
    }
    let Some(child_session_id) = args
        .get("child_session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return tool_err("invalid_params", "`child_session_id` must be a non-empty string");
    };
    let explicit_turn_id = match args.get("turn_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(_) => return tool_err("invalid_params", "`turn_id` must be a non-empty string"),
    };
    let reason = match args.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.trim().to_string()),
        Some(_) => return tool_err("invalid_params", "`reason` must be a string"),
    };

    let ctx = match state.load_context() {
        Ok(c) => c,
        Err(err) => return tool_err("context_unavailable", err.to_string()),
    };
    let parent_session_id = match require_parent_session_id(&ctx) {
        Ok(id) => id,
        Err(err) => return tool_err("parent_session_not_ready", err.to_string()),
    };
    let sess_rec = match verify_child_ownership(state, &ctx, &parent_session_id, child_session_id).await {
        Ok(rec) => rec,
        Err(err) => return tool_err("permission_denied", err.to_string()),
    };
    let Some(turn_id) = explicit_turn_id
        .or_else(|| {
            sess_rec
                .get("active_turn_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| state.known_turn(child_session_id))
    else {
        return tool_err(
            "turn_not_found",
            "child session has no active turn to cancel",
        );
    };

    let mut params = json!({
        "session_id": child_session_id,
        "turn_id": turn_id,
    });
    if let Some(ref r) = reason
        && !r.is_empty()
    {
        params["reason"] = json!(r);
    }

    match state
        .rpc
        .call_rpc(&ctx.runtime_dir, "agent.turn_cancel", params)
        .await
    {
        Ok(val) => tool_result(
            json!({
                "child_session_id": child_session_id,
                "child_turn_id": turn_id,
                "cancelled": val.get("cancelled").and_then(Value::as_bool).unwrap_or(true),
            }),
            false,
        ),
        Err(err) => tool_err("cancel_failed", format!("agent.turn_cancel failed: {err}")),
    }
}

async fn handle_tool_call(id: Value, params: &Value, state: &ServerState) -> Value {
    let Some(obj) = params.as_object() else {
        return rpc_err(id, -32602, "params must be an object");
    };
    let Some(name) = obj.get("name").and_then(Value::as_str) else {
        return rpc_err(id, -32602, "missing tool name");
    };
    let args = match obj.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return rpc_ok(id, tool_err("invalid_params", "arguments must be an object")),
    };
    let result = match name {
        "subagent_spawn" => handle_spawn(state, &args).await,
        "subagent_wait" => handle_wait(state, &args).await,
        "subagent_message" => handle_message(state, &args).await,
        "subagent_cancel" => handle_cancel(state, &args).await,
        _ => return rpc_err(id, -32602, "unknown tool"),
    };
    rpc_ok(id, result)
}

async fn handle_line(line: &[u8], state: &ServerState) -> Option<Value> {
    let req: Value = match serde_json::from_slice(line) {
        Ok(v) => v,
        Err(_) => return Some(rpc_err(Value::Null, -32700, "parse error")),
    };
    let Some(obj) = req.as_object() else {
        return Some(rpc_err(Value::Null, -32600, "invalid request"));
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(rpc_err(
            obj.get("id").cloned().unwrap_or(Value::Null),
            -32600,
            "invalid jsonrpc version",
        ));
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(rpc_err(
            obj.get("id").cloned().unwrap_or(Value::Null),
            -32600,
            "missing method",
        ));
    };
    let id = match obj.get("id") {
        None | Some(Value::Null) => return None,
        Some(v) => v.clone(),
    };
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    Some(match method {
        "initialize" => {
            let protocol = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_PROTOCOL);
            rpc_ok(
                id,
                json!({
                    "protocolVersion": protocol,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "ewe-subagent",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            )
        }
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, tools_list()),
        "tools/call" => handle_tool_call(id, &params, state).await,
        _ => rpc_err(id, -32601, "method not found"),
    })
}

async fn serve<R, W>(reader: R, mut writer: W, state: &ServerState) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut buf)
            .await?;
        if n == 0 {
            return Ok(());
        }
        if buf.len() > MAX_LINE && !buf.ends_with(b"\n") {
            let reply = rpc_err(Value::Null, -32600, "message too large");
            let mut out = serde_json::to_vec(&reply)?;
            out.push(b'\n');
            writer.write_all(&out).await?;
            writer.flush().await?;
            return Ok(());
        }
        let trimmed = std::str::from_utf8(&buf).map(str::trim);
        if trimmed.is_ok_and(str::is_empty) {
            continue;
        }
        let slice = trimmed.map(str::as_bytes).unwrap_or(&buf);
        if let Some(reply) = handle_line(slice, state).await {
            let mut out = serde_json::to_vec(&reply)?;
            out.push(b'\n');
            writer.write_all(&out).await?;
            writer.flush().await?;
        }
    }
}

fn resolve_context_path(args: &[String]) -> std::result::Result<PathBuf, &'static str> {
    let mut from_arg: Option<PathBuf> = None;
    let mut iter = args.iter().map(String::as_str);
    while let Some(word) = iter.next() {
        match word {
            "--context" if from_arg.is_none() => match iter.next() {
                Some(v) if !v.trim().is_empty() => from_arg = Some(PathBuf::from(v)),
                _ => return Err("invalid_params"),
            },
            _ => return Err("invalid_params"),
        }
    }
    if let Some(p) = from_arg {
        return Ok(p);
    }
    std::env::var_os("EWE_SUBAGENT_CONTEXT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or("missing_context")
}

pub fn run(args: &[String]) -> i32 {
    #[cfg(not(feature = "bridge-sheepcote"))]
    {
        let _ = args;
        eprintln!("{}", json!({"error": {"kind": "unsupported"}}));
        return 2;
    }
    #[cfg(feature = "bridge-sheepcote")]
    {
        let context_path = match resolve_context_path(args) {
            Ok(p) => p,
            Err(kind) => {
                eprintln!("{}", json!({"error": {"kind": kind}}));
                return 2;
            }
        };
        let state = ServerState::new(context_path, Arc::new(LocalWorkerClient::new()));
        let status = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| ())
            .and_then(|rt| {
                rt.block_on(serve(tokio::io::stdin(), tokio::io::stdout(), &state))
                    .map_err(|_| ())
            });
        if status.is_ok() { 0 } else { 2 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ewe_core::agent::write_subagent_mcp_context;

    struct MockRpc {
        calls: Mutex<Vec<(String, Value)>>,
        children: Mutex<Vec<Value>>,
        turn_states: Mutex<HashMap<String, Vec<Value>>>,
        fail_next_turn_start: Mutex<bool>,
    }

    impl MockRpc {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                children: Mutex::new(Vec::new()),
                turn_states: Mutex::new(HashMap::new()),
                fail_next_turn_start: Mutex::new(false),
            }
        }
    }

    impl SubagentRpcClient for MockRpc {
        fn call_rpc<'a>(
            &'a self,
            _runtime_dir: &'a Path,
            method: &'a str,
            params: Value,
        ) -> BoxFuture<'a, Result<Value>> {
            let m = method.to_string();
            self.calls.lock().unwrap().push((m.clone(), params.clone()));
            Box::pin(async move {
                match m.as_str() {
                    "agent.session_open" => {
                        let sid = format!("sess_child_{}", self.children.lock().unwrap().len() + 1);
                        self.children.lock().unwrap().push(json!({
                            "session_id": sid,
                            "parent_session_id": params["parent_session_id"],
                            "role_label": params.get("role_label").cloned().unwrap_or(Value::Null),
                            "active_turn_id": Value::Null,
                        }));
                        Ok(json!({ "session_id": sid }))
                    }
                    "agent.turn_start" => {
                        let mut fail_once = self.fail_next_turn_start.lock().unwrap();
                        if *fail_once {
                            *fail_once = false;
                            bail!("simulated first turn_start failure");
                        }
                        drop(fail_once);
                        let sid = params["session_id"].as_str().unwrap_or_default().to_string();
                        let tid = format!("turn_for_{sid}");
                        if let Some(rec) = self
                            .children
                            .lock()
                            .unwrap()
                            .iter_mut()
                            .find(|c| c["session_id"] == sid)
                        {
                            rec["active_turn_id"] = json!(tid);
                        }
                        Ok(json!({ "turn_id": tid }))
                    }
                    "agent.turn_steer" => {
                        Ok(json!({ "turn_id": "turn_steered", "mode": "steered" }))
                    }
                    "agent.session_list" => {
                        let pid = params["parent_session_id"].as_str();
                        let items: Vec<Value> = self
                            .children
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|c| c["parent_session_id"].as_str() == pid)
                            .cloned()
                            .collect();
                        Ok(json!({ "sessions": items }))
                    }
                    "agent.turn_get" => {
                        let tid = params["turn_id"].as_str().unwrap_or_default();
                        let mut map = self.turn_states.lock().unwrap();
                        if let Some(seq) = map.get_mut(tid)
                            && !seq.is_empty()
                        {
                            return Ok(seq.remove(0));
                        }
                        Ok(json!({
                            "state": "completed",
                            "final_text": "done",
                            "stop_reason": "end_turn"
                        }))
                    }
                    "agent.turn_cancel" => Ok(json!({ "cancelled": true })),
                    other => bail!("unexpected rpc {other}"),
                }
            })
        }
    }

    async fn exchange(input: &str, state: &ServerState) -> Vec<Value> {
        let mut out = Vec::new();
        serve(input.as_bytes(), &mut out, state).await.unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn parse_tool_payload(resp: &Value) -> (Value, bool) {
        let res = &resp["result"];
        let text = res["content"][0]["text"].as_str().unwrap();
        let is_err = res["isError"].as_bool().unwrap();
        (serde_json::from_str(text).unwrap(), is_err)
    }

    #[tokio::test]
    async fn subagent_mcp_spawn_wait_message_cancel_and_security_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        let ctx_path = tmp.path().join("ctx.json");
        write_subagent_mcp_context(
            &ctx_path,
            &SubagentMcpContext {
                runtime_dir: tmp.path().to_path_buf(),
                parent_conversation_id: "conv-ewe".into(),
                parent_session_id: Some("sess_parent".into()),
                parent_turn_id: Some("turn_parent".into()),
                default_profile_id: Some("pi".into()),
                default_cwd: Some(ws.to_string_lossy().into_owned()),
                access: Some("read_only".into()),
                depth: 0,
                max_depth: MAX_SUBAGENT_DEPTH,
                child_max_access: None,
                allowed_bots: Vec::new(),
                dev_mcp_spec: None,
                dev_prompt_section: None,
                resolved_families: std::collections::BTreeMap::new(),
                families_snapshot_path: None,
            },
        )
        .unwrap();

        let rpc = Arc::new(MockRpc::new());
        rpc.turn_states.lock().unwrap().insert(
            "turn_for_sess_child_1".into(),
            vec![
                json!({ "state": "running" }),
                json!({ "state": "completed", "final_text": "audit report ok", "stop_reason": "end_turn" }),
            ],
        );
        let state = ServerState::new(ctx_path, rpc.clone());

        let reqs = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            // Reject privilege escalation above parent read_only
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"hack","access":"workspace"}}}),
            // Reject cwd escape outside parent workspace
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"escape","cwd":"../outside"}}}),
            // Reject forged extra parent_session_id argument
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"forge","parent_session_id":"sess_other"}}}),
            // Valid spawn inside sub directory
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"audit auth","role_label":"Explorer","cwd":"sub"}}}),
            // Wait until completed
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"subagent_wait","arguments":{"child_session_id":"sess_child_1","timeout_ms":5000}}}),
            // Reject wait for unowned child session
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"subagent_wait","arguments":{"child_session_id":"sess_stranger"}}}),
            // Follow-up steer message & cancel
            json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"subagent_message","arguments":{"child_session_id":"sess_child_1","prompt":"check tests","steer":true}}}),
            json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"subagent_cancel","arguments":{"child_session_id":"sess_child_1","reason":"done"}}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";

        let replies = exchange(&reqs, &state).await;
        assert_eq!(replies.len(), 10);
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "ewe-subagent");

        let names: Vec<&str> = replies[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "subagent_spawn",
                "subagent_wait",
                "subagent_message",
                "subagent_cancel"
            ]
        );

        let (p3, e3) = parse_tool_payload(&replies[2]);
        assert!(e3 && p3["error"]["kind"] == "permission_denied");
        let (p4, e4) = parse_tool_payload(&replies[3]);
        assert!(e4 && p4["error"]["kind"] == "permission_denied");
        let (p5, e5) = parse_tool_payload(&replies[4]);
        assert!(e5 && p5["error"]["kind"] == "invalid_params");

        let (p6, e6) = parse_tool_payload(&replies[5]);
        assert!(!e6);
        assert_eq!(p6["child_session_id"], "sess_child_1");
        assert_eq!(p6["child_turn_id"], "turn_for_sess_child_1");
        assert_eq!(p6["role_label"], "Explorer");

        // Verify agent.session_open received authoritative parent topology from context file
        let calls = rpc.calls.lock().unwrap();
        let (_, open_params) = calls.iter().find(|(m, _)| m == "agent.session_open").unwrap();
        assert_eq!(open_params["parent_session_id"], "sess_parent");
        assert_eq!(open_params["parent_turn_id"], "turn_parent");
        assert_eq!(open_params["role_label"], "Explorer");
        assert_eq!(open_params["access"], "read_only");
        drop(calls);

        let (p7, e7) = parse_tool_payload(&replies[6]);
        assert!(!e7);
        assert_eq!(p7["state"], "completed");
        assert_eq!(p7["final_text"], "audit report ok");
        assert_eq!(p7["timed_out"], false);

        let (p8, e8) = parse_tool_payload(&replies[7]);
        assert!(e8 && p8["error"]["kind"] == "permission_denied");

        let (p9, e9) = parse_tool_payload(&replies[8]);
        assert!(!e9 && p9["child_turn_id"] == "turn_steered");

        let (p10, e10) = parse_tool_payload(&replies[9]);
        assert!(!e10 && p10["cancelled"] == true);
    }

    #[tokio::test]
    async fn subagent_wait_returns_immediately_on_waiting_permission() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx_path = tmp.path().join("ctx.json");
        write_subagent_mcp_context(
            &ctx_path,
            &SubagentMcpContext {
                runtime_dir: tmp.path().to_path_buf(),
                parent_conversation_id: "conv-root".into(),
                parent_session_id: Some("sess_root".into()),
                parent_turn_id: Some("turn_root".into()),
                default_profile_id: Some("pi".into()),
                default_cwd: None,
                access: Some("workspace".into()),
                depth: 0,
                max_depth: MAX_SUBAGENT_DEPTH,
                child_max_access: None,
                allowed_bots: Vec::new(),
                dev_mcp_spec: None,
                dev_prompt_section: None,
                resolved_families: std::collections::BTreeMap::new(),
                families_snapshot_path: None,
            },
        )
        .unwrap();

        let rpc = Arc::new(MockRpc::new());
        rpc.children.lock().unwrap().push(json!({
            "session_id": "sess_child_perm",
            "parent_session_id": "sess_root",
            "active_turn_id": "turn_perm"
        }));
        rpc.turn_states.lock().unwrap().insert(
            "turn_perm".into(),
            vec![json!({ "state": "waiting_permission" })],
        );
        let state = ServerState::new(ctx_path, rpc);
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"subagent_wait","arguments":{"child_session_id":"sess_child_perm","timeout_ms":5000}}}).to_string() + "\n";
        let replies = exchange(&req, &state).await;
        let (payload, is_err) = parse_tool_payload(&replies[0]);
        assert!(!is_err);
        assert_eq!(payload["state"], "waiting_permission");
        assert_eq!(payload["waiting_permission"], true);
        assert_eq!(payload["timed_out"], false);
    }

    #[tokio::test]
    async fn subagent_mcp_three_tier_coordinator_and_depth_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("repo");
        std::fs::create_dir_all(&ws).unwrap();
        let root_ctx_path = tmp.path().join("root-ctx.json");
        let dev_spec = json!({
            "transport": "stdio",
            "name": "ewe-devtools",
            "command": "ewe",
            "args": ["dev", "mcp"],
        });
        write_subagent_mcp_context(
            &root_ctx_path,
            &SubagentMcpContext {
                runtime_dir: tmp.path().to_path_buf(),
                parent_conversation_id: "conv-ewe".into(),
                parent_session_id: Some("sess_ewe".into()),
                parent_turn_id: Some("turn_ewe".into()),
                default_profile_id: Some("pi".into()),
                default_cwd: Some(ws.to_string_lossy().into_owned()),
                access: Some("read_only".into()),
                depth: 0,
                max_depth: MAX_SUBAGENT_DEPTH,
                child_max_access: Some("workspace".into()),
                allowed_bots: vec![SubagentBotPreset {
                    tag: "coordinator".into(),
                    name: "coordinator".into(),
                    system_prompt: "You coordinate one feature.".into(),
                    disallowed_tools: vec!["write".into(), "edit".into()],
                    can_spawn_subagents: true,
                    allow_workspace_access: false,
                    model_family: Some("coordinator".into()),
                    pinned_model: None,
                    effort: None,
                }],
                dev_mcp_spec: Some(dev_spec.clone()),
                dev_prompt_section: Some("[DevTools Session]\nTarget: inst-1".into()),
                resolved_families: std::collections::BTreeMap::new(),
                families_snapshot_path: None,
            },
        )
        .unwrap();

        let rpc = Arc::new(MockRpc::new());
        let root_state = ServerState::new(root_ctx_path, rpc.clone());

        // 1) @ewe cannot escalate a generic non-bot worker to workspace, cannot escalate read-only
        //    @coordinator's own turn to workspace, nor spawn an unknown bot.
        let reqs_root = [
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"bypass","access":"workspace"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"bad","bot_tag":"ghost"}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"escalate coord","bot_tag":"coordinator","access":"workspace"}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"Implement search bar","bot_tag":"coordinator","title":"Search bar"}}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        let replies = exchange(&reqs_root, &root_state).await;
        let (p1, e1) = parse_tool_payload(&replies[0]);
        assert!(e1 && p1["error"]["kind"] == "permission_denied");
        let (p2, e2) = parse_tool_payload(&replies[1]);
        assert!(e2 && p2["error"]["kind"] == "invalid_params");
        let (p3, e3) = parse_tool_payload(&replies[2]);
        assert!(e3 && p3["error"]["kind"] == "permission_denied");
        let (p4, e4) = parse_tool_payload(&replies[3]);
        assert!(!e4);
        assert_eq!(p4["bot_tag"], "coordinator");
        assert_eq!(p4["role_label"], "@coordinator · Search bar");
        assert_eq!(p4["depth"], 1);
        let coord_sid = p4["child_session_id"].as_str().unwrap().to_string();

        let coord_ctx_path = {
            let calls = rpc.calls.lock().unwrap();
            let (_, open_params) = calls.iter().find(|(m, _)| m == "agent.session_open").unwrap();
            assert_eq!(open_params["access"], "workspace");
            assert_eq!(open_params["role_label"], "@coordinator · Search bar");
            let mcps = open_params["mcp_servers"].as_array().unwrap();
            let sub_spec = mcps.iter().find(|s| s["name"] == "ewe-subagent").unwrap();
            assert!(mcps.iter().any(|s| s["name"] == "ewe-devtools"));
            let (_, start_params) = calls.iter().find(|(m, _)| m == "agent.turn_start").unwrap();
            assert_eq!(start_params["access"], "read_only");
            let prompt_text = start_params["prompt"][0]["text"].as_str().unwrap();
            assert!(prompt_text.contains("[Bot: @coordinator]"));
            assert!(prompt_text.contains("[DevTools Session]"));
            assert!(prompt_text.contains("Implement search bar"));
            PathBuf::from(sub_spec["env"]["EWE_SUBAGENT_CONTEXT"].as_str().unwrap())
        };

        // Verify persisted child context for @coordinator carries read_only turn access + workspace child_max_access
        let coord_ctx: SubagentMcpContext =
            serde_json::from_str(&std::fs::read_to_string(&coord_ctx_path).unwrap()).unwrap();
        assert_eq!(coord_ctx.depth, 1);
        assert_eq!(coord_ctx.access.as_deref(), Some("read_only"));
        assert_eq!(coord_ctx.child_max_access.as_deref(), Some("workspace"));
        assert!(coord_ctx.allowed_bots.is_empty());

        // Follow-up subagent_message to @coordinator (both steer=false and steer=true) must
        // explicitly attach access="read_only" instead of falling back to session.access="workspace".
        let reqs_msg = [
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"subagent_message","arguments":{"child_session_id":coord_sid,"prompt":"narrow scope","steer":false}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"subagent_message","arguments":{"child_session_id":coord_sid,"prompt":"check edge cases","steer":true}}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        let msg_replies = exchange(&reqs_msg, &root_state).await;
        let (_, me5) = parse_tool_payload(&msg_replies[0]);
        let (_, me6) = parse_tool_payload(&msg_replies[1]);
        assert!(!me5 && !me6);
        {
            let calls = rpc.calls.lock().unwrap();
            let follow_start = calls
                .iter()
                .rev()
                .find(|(m, p)| m == "agent.turn_start" && p["session_id"] == coord_sid)
                .map(|(_, p)| p)
                .unwrap();
            assert_eq!(follow_start["access"], "read_only");
            let follow_steer = calls
                .iter()
                .rev()
                .find(|(m, p)| m == "agent.turn_steer" && p["session_id"] == coord_sid)
                .map(|(_, p)| p)
                .unwrap();
            assert_eq!(follow_steer["access"], "read_only");
        }

        // 2) Coordinator (depth=1) spawns leaf Explorer (read_only), Developer (default workspace),
        //    and Designer (explicit workspace), inheriting ewe-devtools but NEVER receiving ewe-subagent;
        //    nested coordinator is rejected.
        let coord_state = ServerState::new(coord_ctx_path, rpc.clone());
        let reqs_coord = [
            json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"recurse","bot_tag":"coordinator"}}}),
            json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"Inspect search","role_label":"Explorer","access":"read_only"}}}),
            json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"Code search UI","role_label":"Developer"}}}),
            json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"Polish search bar","role_label":"Designer","access":"workspace"}}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        let coord_replies = exchange(&reqs_coord, &coord_state).await;
        let (c10, ce10) = parse_tool_payload(&coord_replies[0]);
        assert!(ce10 && c10["error"]["kind"] == "invalid_params");
        let (c11, ce11) = parse_tool_payload(&coord_replies[1]);
        assert!(!ce11 && c11["depth"] == 2);
        let (c12, ce12) = parse_tool_payload(&coord_replies[2]);
        assert!(!ce12 && c12["depth"] == 2);
        let (c13, ce13) = parse_tool_payload(&coord_replies[3]);
        assert!(!ce13 && c13["depth"] == 2);

        let exp_sid = c11["child_session_id"].as_str().unwrap();
        let dev_sid = c12["child_session_id"].as_str().unwrap();
        let des_sid = c13["child_session_id"].as_str().unwrap();

        let calls = rpc.calls.lock().unwrap();
        let leaf_opens: Vec<&Value> = calls
            .iter()
            .filter(|(m, p)| m == "agent.session_open" && p["parent_session_id"] == coord_sid)
            .map(|(_, p)| p)
            .collect();
        assert_eq!(leaf_opens.len(), 3);
        assert_eq!(leaf_opens[0]["access"], "read_only");
        assert_eq!(leaf_opens[1]["access"], "workspace");
        assert_eq!(leaf_opens[2]["access"], "workspace");
        for leaf in leaf_opens {
            let mcps = leaf["mcp_servers"].as_array().unwrap();
            assert!(
                !mcps.iter().any(|s| s["name"] == "ewe-subagent"),
                "depth=2 leaf must never receive ewe-subagent MCP"
            );
            assert!(
                mcps.iter().any(|s| s["name"] == "ewe-devtools"),
                "leaf inherits ewe-devtools MCP"
            );
        }
        let turn_access_for = |sid: &str| {
            calls
                .iter()
                .find(|(m, p)| m == "agent.turn_start" && p["session_id"] == sid)
                .map(|(_, p)| p["access"].clone())
                .unwrap()
        };
        assert_eq!(turn_access_for(exp_sid), "read_only");
        assert_eq!(turn_access_for(dev_sid), "workspace");
        assert_eq!(turn_access_for(des_sid), "workspace");
    }

    #[tokio::test]
    async fn subagent_message_preserves_readonly_after_restart_and_failed_first_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("repo");
        std::fs::create_dir_all(&ws).unwrap();
        let root_ctx_path = tmp.path().join("root-ctx.json");
        write_subagent_mcp_context(
            &root_ctx_path,
            &SubagentMcpContext {
                runtime_dir: tmp.path().to_path_buf(),
                parent_conversation_id: "conv-ewe".into(),
                parent_session_id: Some("sess_ewe".into()),
                parent_turn_id: Some("turn_ewe".into()),
                default_profile_id: Some("pi".into()),
                default_cwd: Some(ws.to_string_lossy().into_owned()),
                access: Some("read_only".into()),
                depth: 0,
                max_depth: MAX_SUBAGENT_DEPTH,
                child_max_access: Some("workspace".into()),
                allowed_bots: vec![SubagentBotPreset {
                    tag: "coordinator".into(),
                    name: "coordinator".into(),
                    system_prompt: "You coordinate one feature.".into(),
                    disallowed_tools: vec!["Write".into(), "EDIT".into()],
                    can_spawn_subagents: true,
                    allow_workspace_access: false,
                    model_family: Some("coordinator".into()),
                    pinned_model: None,
                    effort: None,
                }],
                dev_mcp_spec: None,
                dev_prompt_section: None,
                resolved_families: std::collections::BTreeMap::new(),
                families_snapshot_path: None,
            },
        )
        .unwrap();

        let rpc = Arc::new(MockRpc::new());
        let state = ServerState::new(root_ctx_path.clone(), rpc.clone());

        // 1) Spawn @coordinator normally, verify persisted turn-access file is created
        let spawn_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "subagent_spawn",
                "arguments": {
                    "prompt": "Coordinate feature",
                    "bot_tag": "coordinator",
                    "title": "Feature A"
                }
            }
        })
        .to_string()
            + "\n";
        let spawn_replies = exchange(&spawn_req, &state).await;
        let (p_spawn, err_spawn) = parse_tool_payload(&spawn_replies[0]);
        assert!(!err_spawn);
        let coord_sid = p_spawn["child_session_id"].as_str().unwrap().to_string();

        let persisted_path = child_turn_access_path(tmp.path(), &coord_sid);
        assert!(persisted_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&persisted_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // 2) Simulate MCP process restart with brand-new ServerState (empty in-memory child_turn_access)
        let restarted_state = ServerState::new(root_ctx_path.clone(), rpc.clone());
        assert!(restarted_state.known_turn_access(&coord_sid).is_none());
        let restart_msgs = [
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"subagent_message","arguments":{"child_session_id":coord_sid,"prompt":"after restart start","steer":false}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"subagent_message","arguments":{"child_session_id":coord_sid,"prompt":"after restart steer","steer":true}}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        let restart_replies = exchange(&restart_msgs, &restarted_state).await;
        assert!(!parse_tool_payload(&restart_replies[0]).1);
        assert!(!parse_tool_payload(&restart_replies[1]).1);
        {
            let calls = rpc.calls.lock().unwrap();
            let last_start = calls
                .iter()
                .rev()
                .find(|(m, p)| m == "agent.turn_start" && p["session_id"] == coord_sid)
                .map(|(_, p)| p)
                .unwrap();
            assert_eq!(last_start["access"], "read_only");
            let last_steer = calls
                .iter()
                .rev()
                .find(|(m, p)| m == "agent.turn_steer" && p["session_id"] == coord_sid)
                .map(|(_, p)| p)
                .unwrap();
            assert_eq!(last_steer["access"], "read_only");
        }

        // Even if the persisted file is absent, role_label / fail-closed parent access still enforces read_only
        let _ = std::fs::remove_file(&persisted_path);
        let cold_state = ServerState::new(root_ctx_path.clone(), rpc.clone());
        let cold_msg = json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"subagent_message","arguments":{"child_session_id":coord_sid,"prompt":"cold fallback","steer":false}}}).to_string() + "\n";
        let cold_replies = exchange(&cold_msg, &cold_state).await;
        assert!(!parse_tool_payload(&cold_replies[0]).1);
        {
            let calls = rpc.calls.lock().unwrap();
            let last_start = calls
                .iter()
                .rev()
                .find(|(m, p)| m == "agent.turn_start" && p["session_id"] == coord_sid)
                .map(|(_, p)| p)
                .unwrap();
            assert_eq!(last_start["access"], "read_only");
        }

        // 3) Simulate session_open succeeding while first turn_start fails; subsequent subagent_message
        //    must still explicitly pass access="read_only" (both same process and after restart).
        *rpc.fail_next_turn_start.lock().unwrap() = true;
        let fail_spawn_req = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "subagent_spawn",
                "arguments": {
                    "prompt": "Retry target",
                    "bot_tag": "coordinator",
                    "title": "Feature B"
                }
            }
        })
        .to_string()
            + "\n";
        let fail_replies = exchange(&fail_spawn_req, &state).await;
        let (p_fail, is_err_fail) = parse_tool_payload(&fail_replies[0]);
        assert!(is_err_fail && p_fail["error"]["kind"] == "turn_start_failed");

        let retry_sid = rpc
            .children
            .lock()
            .unwrap()
            .last()
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(state.known_turn_access(&retry_sid).as_deref(), Some("read_only"));
        assert!(child_turn_access_path(tmp.path(), &retry_sid).exists());

        let retry_msg = json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"subagent_message","arguments":{"child_session_id":retry_sid,"prompt":"retry turn","steer":false}}}).to_string() + "\n";
        let retry_replies = exchange(&retry_msg, &state).await;
        assert!(!parse_tool_payload(&retry_replies[0]).1);

        let retry_restarted = ServerState::new(root_ctx_path, rpc.clone());
        let retry_steer = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"subagent_message","arguments":{"child_session_id":retry_sid,"prompt":"retry steer","steer":true}}}).to_string() + "\n";
        let retry_steer_replies = exchange(&retry_steer, &retry_restarted).await;
        assert!(!parse_tool_payload(&retry_steer_replies[0]).1);

        let calls = rpc.calls.lock().unwrap();
        let retry_start_call = calls
            .iter()
            .rev()
            .find(|(m, p)| m == "agent.turn_start" && p["session_id"] == retry_sid)
            .map(|(_, p)| p)
            .unwrap();
        assert_eq!(retry_start_call["access"], "read_only");
        let retry_steer_call = calls
            .iter()
            .rev()
            .find(|(m, p)| m == "agent.turn_steer" && p["session_id"] == retry_sid)
            .map(|(_, p)| p)
            .unwrap();
        assert_eq!(retry_steer_call["access"], "read_only");
    }

    #[tokio::test]
    async fn subagent_spawn_fail_closes_none_ceiling_and_readonly_orchestrator_child_max_access() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx_path = tmp.path().join("none-ceiling-ctx.json");
        write_subagent_mcp_context(
            &ctx_path,
            &SubagentMcpContext {
                runtime_dir: tmp.path().to_path_buf(),
                parent_conversation_id: "conv-none".into(),
                parent_session_id: Some("sess_none".into()),
                parent_turn_id: Some("turn_none".into()),
                default_profile_id: Some("pi".into()),
                default_cwd: None,
                access: None,
                depth: 0,
                max_depth: MAX_SUBAGENT_DEPTH,
                child_max_access: None,
                allowed_bots: vec![SubagentBotPreset {
                    tag: "coordinator".into(),
                    name: "coordinator".into(),
                    system_prompt: "Read-only coord".into(),
                    disallowed_tools: vec!["Write".into()],
                    can_spawn_subagents: true,
                    allow_workspace_access: false,
                    model_family: None,
                    pinned_model: None,
                    effort: None,
                }],
                dev_mcp_spec: None,
                dev_prompt_section: None,
                resolved_families: std::collections::BTreeMap::new(),
                families_snapshot_path: None,
            },
        )
        .unwrap();

        let rpc = Arc::new(MockRpc::new());
        let state = ServerState::new(ctx_path, rpc.clone());
        let reqs = [
            // turn_access_ceiling is None -> fail-closed rank 0 rejects workspace
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"escalate","access":"workspace"}}}),
            // coordinator spawned without workspace parent or child_max_access gets read_only session & child_max_access = None
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"subagent_spawn","arguments":{"prompt":"coord","bot_tag":"coordinator"}}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        let replies = exchange(&reqs, &state).await;
        let (p1, e1) = parse_tool_payload(&replies[0]);
        assert!(e1 && p1["error"]["kind"] == "permission_denied");
        let (_, e2) = parse_tool_payload(&replies[1]);
        assert!(!e2);

        let coord_ctx_path = {
            let calls = rpc.calls.lock().unwrap();
            let (_, open_params) = calls.iter().find(|(m, _)| m == "agent.session_open").unwrap();
            assert_eq!(open_params["access"], "read_only");
            let mcps = open_params["mcp_servers"].as_array().unwrap();
            let sub_spec = mcps.iter().find(|s| s["name"] == "ewe-subagent").unwrap();
            PathBuf::from(sub_spec["env"]["EWE_SUBAGENT_CONTEXT"].as_str().unwrap())
        };
        let coord_ctx: SubagentMcpContext =
            serde_json::from_str(&std::fs::read_to_string(&coord_ctx_path).unwrap()).unwrap();
        assert_eq!(coord_ctx.access.as_deref(), Some("read_only"));
        assert!(coord_ctx.child_max_access.is_none());
    }

    #[tokio::test]
    async fn subagent_spawn_propagates_and_hot_reloads_model_families_across_depth() {
        use ewe_core::model_families::{
            ResolvedModelProvenance, write_subagent_families_snapshot,
        };
        use std::collections::BTreeMap;

        let tmp = tempfile::tempdir().unwrap();
        let snap_path = tmp.path().join("families-shared.json");
        let mut initial_families = BTreeMap::new();
        initial_families.insert(
            "coordinator".to_string(),
            ResolvedModelProvenance {
                family_id: Some("coordinator".into()),
                profile_id: Some("claude-code-acp".into()),
                resolved_model_id: Some("claude-opus-4-6".into()),
                resolved_model_name: Some("Claude Opus 4.6".into()),
                resolved_effort: Some("high".into()),
                matched_rule: Some("/opus/i".into()),
                fell_back: false,
                available: true,
                error: None,
            },
        );
        initial_families.insert(
            "fast".to_string(),
            ResolvedModelProvenance {
                family_id: Some("fast".into()),
                profile_id: Some("claude-code-acp".into()),
                resolved_model_id: Some("claude-haiku-4-5".into()),
                resolved_model_name: Some("Claude Haiku 4.5".into()),
                resolved_effort: Some("low".into()),
                matched_rule: Some("/haiku/i".into()),
                fell_back: false,
                available: true,
                error: None,
            },
        );
        write_subagent_families_snapshot(&snap_path, &initial_families).unwrap();

        let root_ctx_path = tmp.path().join("root-mf-ctx.json");
        write_subagent_mcp_context(
            &root_ctx_path,
            &SubagentMcpContext {
                runtime_dir: tmp.path().to_path_buf(),
                parent_conversation_id: "conv-ewe".into(),
                parent_session_id: Some("sess_ewe".into()),
                parent_turn_id: Some("turn_ewe".into()),
                default_profile_id: Some("pi".into()),
                default_cwd: None,
                access: Some("read_only".into()),
                depth: 0,
                max_depth: MAX_SUBAGENT_DEPTH,
                child_max_access: Some("workspace".into()),
                allowed_bots: vec![SubagentBotPreset {
                    tag: "coordinator".into(),
                    name: "coordinator".into(),
                    system_prompt: "Coordinate".into(),
                    disallowed_tools: vec!["write".into()],
                    can_spawn_subagents: true,
                    allow_workspace_access: false,
                    model_family: Some("coordinator".into()),
                    pinned_model: None,
                    effort: None,
                }],
                dev_mcp_spec: None,
                dev_prompt_section: None,
                resolved_families: initial_families.clone(),
                families_snapshot_path: Some(snap_path.clone()),
            },
        )
        .unwrap();

        let rpc = Arc::new(MockRpc::new());
        let root_state = ServerState::new(root_ctx_path, rpc.clone());

        // 1) depth-0 @ewe 派发 @coordinator -> 自动命中 coordinator 家族（claude-code-acp + claude-opus-4-6 + high）
        let spawn_coord = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "subagent_spawn",
                "arguments": {
                    "prompt": "Plan model families",
                    "bot_tag": "coordinator",
                    "title": "Model Families"
                }
            }
        })
        .to_string()
            + "\n";
        let replies1 = exchange(&spawn_coord, &root_state).await;
        assert!(!parse_tool_payload(&replies1[0]).1);

        let coord_ctx_path = {
            let calls = rpc.calls.lock().unwrap();
            let (_, open_p) = calls.iter().find(|(m, _)| m == "agent.session_open").unwrap();
            assert_eq!(open_p["profile_id"], "claude-code-acp");
            assert_eq!(open_p["model"], "claude-opus-4-6");
            let (_, start_p) = calls.iter().find(|(m, _)| m == "agent.turn_start").unwrap();
            assert_eq!(start_p["model"], "claude-opus-4-6");
            assert_eq!(start_p["effort"], "high");
            let mcps = open_p["mcp_servers"].as_array().unwrap();
            let sub_spec = mcps.iter().find(|s| s["name"] == "ewe-subagent").unwrap();
            PathBuf::from(sub_spec["env"]["EWE_SUBAGENT_CONTEXT"].as_str().unwrap())
        };

        // 2) depth-1 @coordinator 派发 Explorer (model_family: "fast") -> 命中 claude-haiku-4-5 + low
        let coord_state = ServerState::new(coord_ctx_path, rpc.clone());
        let spawn_exp1 = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "subagent_spawn",
                "arguments": {
                    "prompt": "Explore settings",
                    "role_label": "Explorer",
                    "access": "read_only",
                    "model_family": "fast"
                }
            }
        })
        .to_string()
            + "\n";
        let replies2 = exchange(&spawn_exp1, &coord_state).await;
        assert!(!parse_tool_payload(&replies2[0]).1);
        {
            let calls = rpc.calls.lock().unwrap();
            let (_, open_p) = calls.iter().rev().find(|(m, _)| m == "agent.session_open").unwrap();
            assert_eq!(open_p["model"], "claude-haiku-4-5");
            let (_, start_p) = calls.iter().rev().find(|(m, _)| m == "agent.turn_start").unwrap();
            assert_eq!(start_p["effort"], "low");
        }

        // 3) 运行中途宿主更新共享 families-shared.json -> 已运行的 depth-1 @coordinator 立即生效新模型
        let mut updated_families = initial_families;
        updated_families.get_mut("fast").unwrap().profile_id = Some("gemini".into());
        updated_families.get_mut("fast").unwrap().resolved_model_id =
            Some("gemini-2.5-flash".into());
        write_subagent_families_snapshot(&snap_path, &updated_families).unwrap();

        let spawn_exp2 = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "subagent_spawn",
                "arguments": {
                    "prompt": "Explore again",
                    "role_label": "Explorer",
                    "access": "read_only",
                    "model_family": "fast"
                }
            }
        })
        .to_string()
            + "\n";
        let replies3 = exchange(&spawn_exp2, &coord_state).await;
        assert!(!parse_tool_payload(&replies3[0]).1);
        {
            let calls = rpc.calls.lock().unwrap();
            let (_, open_p) = calls.iter().rev().find(|(m, _)| m == "agent.session_open").unwrap();
            assert_eq!(open_p["profile_id"], "gemini");
            assert_eq!(open_p["model"], "gemini-2.5-flash");
        }
    }
}
