//! 独立预览的公共票据存储与 HTTP 响应处理逻辑（由 `preview.rs`、`preview_worker.rs` 与 `ewe-platform::web` 共用）。
//!
//! 统一维护票据 TTL、格式校验、Loopback Host 校验、CSP 响应头与 `/__dev/preview.{html,bundle.js,state,cmd}`
//! 路由语义，避免多处复制粘贴导致策略漂移。

use crate::preview::{StandaloneMountReceipt, StandalonePreviewPayload, StandaloneTicketHandle};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};

pub const MAX_STANDALONE_TICKETS: usize = 32;
pub const STANDALONE_TICKET_TTL: Duration = Duration::from_secs(120);
pub const INTERACTIVE_TICKET_TTL: Duration = Duration::from_secs(600);
pub const MAX_PREVIEW_STATE_BODY_BYTES: usize = 4096;
pub const PREVIEW_CMD_LONG_POLL_TIMEOUT: Duration = Duration::from_secs(35);

pub const EMBEDDED_DEV_PREVIEW_HTML: &str = include_str!("../../../assets/web/dev-preview.html");

pub const PREVIEW_HTML_CSP: &str = "default-src 'none'; script-src 'self' 'unsafe-inline' blob: 'wasm-unsafe-eval'; style-src 'unsafe-inline'; connect-src 'self' blob:; img-src data: blob:; frame-src 'self' about: blob:; base-uri 'none'; form-action 'none'";

pub fn generate_preview_ticket() -> Result<String, &'static str> {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|_| "denied")?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn is_valid_preview_ticket(ticket: &str) -> bool {
    ticket.len() == 48
        && ticket
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_valid_preview_state(state: &str) -> bool {
    matches!(
        state,
        "mounted" | "error" | "runtime_error" | "runtime_not_ready"
    )
}

/// 防 DNS Rebinding：仅放行绑定本机 loopback 端口的 Host 请求头。
pub fn is_dev_loopback_host(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    host.eq_ignore_ascii_case(&format!("127.0.0.1:{port}"))
        || host.eq_ignore_ascii_case(&format!("localhost:{port}"))
        || host.eq_ignore_ascii_case(&format!("[::1]:{port}"))
        || (port == 80
            && (host.eq_ignore_ascii_case("localhost")
                || host == "127.0.0.1"
                || host == "[::1]"))
}

pub fn escape_json_for_script_tag(value: &Value) -> String {
    value
        .to_string()
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub fn truncate_sanitized(raw: &str, max: usize) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

struct StandaloneTicket {
    payload: StandalonePreviewPayload,
    expires: Instant,
    reusable: bool,
    html_consumed: bool,
    bundle_consumed: bool,
    harness_consumed: bool,
    state_consumed: bool,
    state_tx: Option<oneshot::Sender<StandaloneMountReceipt>>,
    cmd_tx: mpsc::Sender<Value>,
    cmd_rx: Arc<AsyncMutex<mpsc::Receiver<Value>>>,
}

impl StandaloneTicket {
    fn is_expired(&self, now: Instant) -> bool {
        self.expires <= now
    }
}

/// 进程内与 `_dev-preview` 子进程共用的独立预览票据仓库。
#[derive(Default)]
pub struct StandaloneTicketStore {
    tickets: Mutex<HashMap<String, StandaloneTicket>>,
}

impl StandaloneTicketStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn ttl_for(reusable: bool) -> Duration {
        if reusable {
            INTERACTIVE_TICKET_TTL
        } else {
            STANDALONE_TICKET_TTL
        }
    }

    /// 签发新票据并返回挂载回执接收端与命令发送端（供 `PreviewHub` 使用）。
    pub fn issue(
        &self,
        payload: StandalonePreviewPayload,
        reusable: bool,
    ) -> Result<StandaloneTicketHandle, &'static str> {
        let token = generate_preview_ticket()?;
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| !t.is_expired(now));
        if tickets.len() >= MAX_STANDALONE_TICKETS {
            return Err("busy");
        }
        let (tx, rx) = oneshot::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        tickets.insert(
            token.clone(),
            StandaloneTicket {
                payload,
                expires: now + Self::ttl_for(reusable),
                reusable,
                html_consumed: false,
                bundle_consumed: false,
                harness_consumed: false,
                state_consumed: false,
                state_tx: Some(tx),
                cmd_tx: cmd_tx.clone(),
                cmd_rx: Arc::new(AsyncMutex::new(cmd_rx)),
            },
        );
        Ok(StandaloneTicketHandle {
            ticket: token,
            receipt_rx: rx,
            cmd_tx,
        })
    }

    /// 登记由父进程预先生成的票据（供 `_dev-preview` 子进程使用）。
    pub fn insert_external(
        &self,
        ticket: String,
        payload: StandalonePreviewPayload,
        reusable: bool,
    ) -> bool {
        if !is_valid_preview_ticket(&ticket) {
            return false;
        }
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| !t.is_expired(now));
        if tickets.len() >= MAX_STANDALONE_TICKETS {
            return false;
        }
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        tickets.insert(
            ticket,
            StandaloneTicket {
                payload,
                expires: now + Self::ttl_for(reusable),
                reusable,
                html_consumed: false,
                bundle_consumed: false,
                harness_consumed: false,
                state_consumed: false,
                state_tx: None,
                cmd_tx,
                cmd_rx: Arc::new(AsyncMutex::new(cmd_rx)),
            },
        );
        true
    }

    /// 消费 HTML 票据（一次性票据仅可读一次；`reusable` 审阅票据可在 TTL 内刷新复用）。
    pub fn take_html(&self, token: &str) -> Option<StandalonePreviewPayload> {
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| !t.is_expired(now));
        let entry = tickets.get_mut(token)?;
        if (!entry.reusable && entry.html_consumed) || entry.is_expired(now) {
            return None;
        }
        if !entry.reusable {
            entry.html_consumed = true;
        }
        Some(entry.payload.clone())
    }

    /// 消费候选 bundle 票据（一次性票据仅可读一次；`reusable` 审阅票据可在 TTL 内刷新复用）。
    pub fn take_bundle(&self, token: &str) -> Option<String> {
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| !t.is_expired(now));
        let entry = tickets.get_mut(token)?;
        if (!entry.reusable && entry.bundle_consumed) || entry.is_expired(now) {
            return None;
        }
        if !entry.reusable {
            entry.bundle_consumed = true;
        }
        Some(entry.payload.js_code.clone())
    }

    /// 消费单树扩展预览所需的 Preview Harness（`SdkMode::Runtime`）票据。
    pub fn take_harness(&self, token: &str) -> Option<String> {
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| !t.is_expired(now));
        let entry = tickets.get_mut(token)?;
        if (!entry.reusable && entry.harness_consumed) || entry.is_expired(now) {
            return None;
        }
        let code = entry.payload.harness_code.clone()?;
        if !entry.reusable {
            entry.harness_consumed = true;
        }
        Some(code)
    }

    /// 一次性接收独立预览页的挂载终态回执（`/__dev/preview.state`）。
    /// 返回被接受的回执（供子进程向父进程转发），同时触发进程内 `state_tx`。
    pub fn receive_state(
        &self,
        token: &str,
        state: String,
        error: Option<String>,
    ) -> Option<StandaloneMountReceipt> {
        if !is_valid_preview_state(&state) {
            return None;
        }
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| !t.is_expired(now));
        let entry = tickets.get_mut(token)?;
        if entry.state_consumed || entry.is_expired(now) {
            return None;
        }
        entry.state_consumed = true;
        let tx = entry.state_tx.take();
        drop(tickets);

        let receipt = StandaloneMountReceipt {
            state,
            error: error.map(|e| truncate_sanitized(&e, 240)),
        };
        if let Some(tx) = tx {
            let _ = tx.send(receipt.clone());
        }
        Some(receipt)
    }

    /// 获取绑定到有效 ticket 的命令接收端（供 `/__dev/preview.cmd` 长轮询使用）。
    pub fn cmd_rx(&self, token: &str) -> Option<Arc<AsyncMutex<mpsc::Receiver<Value>>>> {
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| !t.is_expired(now));
        tickets.get(token).map(|e| e.cmd_rx.clone())
    }

    /// 向指定 ticket 投递一条宿主固定夹具命令（供 `_dev-preview` 子进程转发使用）。
    pub fn send_cmd(&self, token: &str, msg: Value) -> bool {
        let tx = self
            .tickets
            .lock()
            .unwrap()
            .get(token)
            .map(|e| e.cmd_tx.clone());
        tx.is_some_and(|tx| tx.try_send(msg).is_ok())
    }

    pub fn revoke(&self, token: &str) {
        self.tickets.lock().unwrap().remove(token);
    }

    pub fn revoke_for_previews(&self, preview_ids: &[String]) {
        if preview_ids.is_empty() {
            return;
        }
        self.tickets
            .lock()
            .unwrap()
            .retain(|_, t| !preview_ids.iter().any(|id| id == &t.payload.preview_id));
    }

    pub fn clear(&self) {
        self.tickets.lock().unwrap().clear();
    }
}

/// 框架无关的独立预览 HTTP 响应表示，由 Axum 与极简 TCP HTTP/1.1 响应器分别适配输出。
pub struct PreviewHttpResponse {
    pub status: u16,
    pub reason: &'static str,
    pub headers: Vec<(&'static str, &'static str)>,
    pub body: Vec<u8>,
}

impl PreviewHttpResponse {
    fn new(
        status: u16,
        reason: &'static str,
        headers: Vec<(&'static str, &'static str)>,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            status,
            reason,
            headers,
            body: body.into(),
        }
    }
}

pub fn render_preview_html(
    payload: &StandalonePreviewPayload,
    ticket: &str,
    web_dir: Option<&Path>,
) -> String {
    let cfg = json!({
        "previewId": payload.preview_id,
        "modKey": payload.mod_key,
        "modId": payload.mod_id,
        "revision": payload.revision,
        "loadId": payload.load_id,
        "declaredCaps": payload.declared_caps,
        "bundleUrl": format!("/__dev/preview.bundle.js?ticket={ticket}"),
        "harnessUrl": payload.harness_code.as_ref().map(|_| format!("/__dev/preview.harness.js?ticket={ticket}")),
        "stateUrl": format!("/__dev/preview.state?ticket={ticket}"),
        "cmdUrl": format!("/__dev/preview.cmd?ticket={ticket}"),
        "nshBase": "/nsh",
        "fixture": {
            "name": payload.fixture_name,
            "agent": payload.agent,
            "theme": payload.theme,
        },
    });
    let template = web_dir
        .and_then(|dir| fs::read_to_string(dir.join("dev-preview.html")).ok())
        .unwrap_or_else(|| EMBEDDED_DEV_PREVIEW_HTML.to_owned());
    template.replace("__EWE_PREVIEW_CONFIG__", &escape_json_for_script_tag(&cfg))
}

pub fn handle_preview_html(
    store: &StandaloneTicketStore,
    runtime_ready: bool,
    ticket: Option<&str>,
    web_dir: Option<&Path>,
) -> PreviewHttpResponse {
    if !runtime_ready {
        return PreviewHttpResponse::new(
            503,
            "Service Unavailable",
            vec![
                ("Content-Type", "text/plain; charset=utf-8"),
                ("Cache-Control", "no-store"),
            ],
            b"runtime_not_ready",
        );
    }
    let Some(ticket) = ticket.filter(|t| is_valid_preview_ticket(t)) else {
        return PreviewHttpResponse::new(
            401,
            "Unauthorized",
            vec![("Cache-Control", "no-store")],
            b"invalid preview ticket",
        );
    };
    let Some(payload) = store.take_html(ticket) else {
        return PreviewHttpResponse::new(
            401,
            "Unauthorized",
            vec![("Cache-Control", "no-store")],
            b"expired or consumed preview ticket",
        );
    };
    let html = render_preview_html(&payload, ticket, web_dir);
    PreviewHttpResponse::new(
        200,
        "OK",
        vec![
            ("Content-Type", "text/html; charset=utf-8"),
            ("Cache-Control", "no-store"),
            ("Referrer-Policy", "no-referrer"),
            ("X-Content-Type-Options", "nosniff"),
            ("Content-Security-Policy", PREVIEW_HTML_CSP),
        ],
        html.into_bytes(),
    )
}

pub fn handle_preview_bundle(
    store: &StandaloneTicketStore,
    ticket: Option<&str>,
) -> PreviewHttpResponse {
    let Some(ticket) = ticket.filter(|t| is_valid_preview_ticket(t)) else {
        return PreviewHttpResponse::new(
            401,
            "Unauthorized",
            vec![("Cache-Control", "no-store")],
            b"invalid preview ticket",
        );
    };
    let Some(js_code) = store.take_bundle(ticket) else {
        return PreviewHttpResponse::new(
            401,
            "Unauthorized",
            vec![("Cache-Control", "no-store")],
            b"expired or consumed preview bundle ticket",
        );
    };
    PreviewHttpResponse::new(
        200,
        "OK",
        vec![
            ("Content-Type", "text/javascript; charset=utf-8"),
            ("Cache-Control", "no-store"),
            ("X-Content-Type-Options", "nosniff"),
        ],
        js_code.into_bytes(),
    )
}

pub fn handle_preview_harness(
    store: &StandaloneTicketStore,
    ticket: Option<&str>,
) -> PreviewHttpResponse {
    let Some(ticket) = ticket.filter(|t| is_valid_preview_ticket(t)) else {
        return PreviewHttpResponse::new(
            401,
            "Unauthorized",
            vec![("Cache-Control", "no-store")],
            b"invalid preview ticket",
        );
    };
    let Some(harness_code) = store.take_harness(ticket) else {
        return PreviewHttpResponse::new(
            404,
            "Not Found",
            vec![("Cache-Control", "no-store")],
            b"preview harness unavailable",
        );
    };
    PreviewHttpResponse::new(
        200,
        "OK",
        vec![
            ("Content-Type", "text/javascript; charset=utf-8"),
            ("Cache-Control", "no-store"),
            ("X-Content-Type-Options", "nosniff"),
        ],
        harness_code.into_bytes(),
    )
}

pub fn handle_preview_state(
    store: &StandaloneTicketStore,
    ticket: Option<&str>,
    body: &[u8],
) -> (PreviewHttpResponse, Option<StandaloneMountReceipt>) {
    let Some(ticket) = ticket.filter(|t| is_valid_preview_ticket(t)) else {
        return (PreviewHttpResponse::new(401, "Unauthorized", vec![], b""), None);
    };
    let Ok(val) = serde_json::from_slice::<Value>(body) else {
        return (PreviewHttpResponse::new(400, "Bad Request", vec![], b""), None);
    };
    let Some(preview_state) = val["state"].as_str() else {
        return (PreviewHttpResponse::new(400, "Bad Request", vec![], b""), None);
    };
    let error = val["error"].as_str().map(str::to_owned);
    let Some(receipt) = store.receive_state(ticket, preview_state.to_owned(), error) else {
        return (PreviewHttpResponse::new(401, "Unauthorized", vec![], b""), None);
    };
    (
        PreviewHttpResponse::new(204, "No Content", vec![], b""),
        Some(receipt),
    )
}

pub async fn handle_preview_cmd(
    store: &StandaloneTicketStore,
    ticket: Option<&str>,
) -> PreviewHttpResponse {
    let Some(ticket) = ticket.filter(|t| is_valid_preview_ticket(t)) else {
        return PreviewHttpResponse::new(401, "Unauthorized", vec![], b"");
    };
    let Some(rx) = store.cmd_rx(ticket) else {
        return PreviewHttpResponse::new(410, "Gone", vec![], b"");
    };
    let mut guard = rx.lock().await;
    match tokio::time::timeout(PREVIEW_CMD_LONG_POLL_TIMEOUT, guard.recv()).await {
        Ok(Some(cmd)) => PreviewHttpResponse::new(
            200,
            "OK",
            vec![
                ("Content-Type", "application/json; charset=utf-8"),
                ("Cache-Control", "no-store"),
                ("X-Content-Type-Options", "nosniff"),
            ],
            cmd.to_string().into_bytes(),
        ),
        Ok(None) => PreviewHttpResponse::new(410, "Gone", vec![], b""),
        Err(_) => PreviewHttpResponse::new(204, "No Content", vec![], b""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload() -> StandalonePreviewPayload {
        StandalonePreviewPayload {
            preview_id: "prev-1".into(),
            mod_key: "conversation".into(),
            mod_id: "mod.local.conversation".into(),
            revision: "rev-1".into(),
            load_id: 1,
            declared_caps: json!([]),
            js_code: "console.log('ok');".into(),
            harness_code: None,
            fixture_name: "two-sessions".into(),
            agent: json!({}),
            theme: json!({}),
        }
    }

    #[test]
    fn ticket_store_enforces_one_shot_and_reusable_semantics() {
        let store = StandaloneTicketStore::new();
        let handle = store.issue(sample_payload(), false).unwrap();
        assert!(is_valid_preview_ticket(&handle.ticket));

        // 一次性票据：HTML 与 bundle 各仅允许读取一次
        assert_eq!(
            handle_preview_html(&store, false, Some(&handle.ticket), None).status,
            503
        );
        assert_eq!(
            handle_preview_html(&store, true, Some(&handle.ticket), None).status,
            200
        );
        assert_eq!(
            handle_preview_html(&store, true, Some(&handle.ticket), None).status,
            401
        );
        assert_eq!(
            handle_preview_bundle(&store, Some(&handle.ticket)).status,
            200
        );
        assert_eq!(
            handle_preview_bundle(&store, Some(&handle.ticket)).status,
            401
        );

        // state 一次性提交
        let (resp1, rec1) =
            handle_preview_state(&store, Some(&handle.ticket), br#"{"state":"mounted"}"#);
        assert_eq!(resp1.status, 204);
        assert_eq!(rec1.unwrap().state, "mounted");
        let (resp2, rec2) =
            handle_preview_state(&store, Some(&handle.ticket), br#"{"state":"mounted"}"#);
        assert_eq!(resp2.status, 401);
        assert!(rec2.is_none());

        // reusable 票据可重复读取 HTML 与 bundle，revoke 后立即失效
        let reusable = store.issue(sample_payload(), true).unwrap();
        assert_eq!(
            handle_preview_html(&store, true, Some(&reusable.ticket), None).status,
            200
        );
        assert_eq!(
            handle_preview_html(&store, true, Some(&reusable.ticket), None).status,
            200
        );
        store.revoke(&reusable.ticket);
        assert_eq!(
            handle_preview_html(&store, true, Some(&reusable.ticket), None).status,
            401
        );
    }

    #[test]
    fn loopback_host_validation_rejects_external_hosts() {
        assert!(is_dev_loopback_host(Some("127.0.0.1:8080"), 8080));
        assert!(is_dev_loopback_host(Some("localhost:8080"), 8080));
        assert!(is_dev_loopback_host(Some("[::1]:8080"), 8080));
        assert!(is_dev_loopback_host(Some("localhost"), 80));
        assert!(!is_dev_loopback_host(Some("evil.example:8080"), 8080));
        assert!(!is_dev_loopback_host(Some("127.0.0.1:9999"), 8080));
        assert!(!is_dev_loopback_host(None, 8080));
    }
}
