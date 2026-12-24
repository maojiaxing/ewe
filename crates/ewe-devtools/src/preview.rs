//! M3：受控隔离预览与固定夹具（仅在宿主已配对 `preview` 范围的目标 Web 页面定向执行）。
//!
//! 安全边界（见 docs/designs/devtools_design.md §7）：
//! - 不使用全局 `state_tx` 广播，通过按 `viewId` 绑定的有界定向通道发送到目标页面；
//! - 预览帧使用独立 `sandbox="allow-scripts"` iframe，不加入生产 `iframePool` / `modBundleCache` / WS 生产 RPC；
//! - 仅支持白名单固定夹具名，所有宿主调用仅由模拟状态响应，拒绝任何未知方法或生产回退。

use crate::{
    drafts,
    headless::{artifacts, cdp},
    preview_worker::PreviewWorkerManager,
    service::{RpcResult, Service},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use ulid::Ulid;

pub(super) const METHODS: &[&str] = &[
    "dev.preview.open",
    "dev.preview.status",
    "dev.preview.close",
    "dev.preview.worktree",
    "dev.fixture.apply",
];

const MAX_PREVIEWS_PER_GRANT: usize = 8;
const MAX_CLOSED_PREVIEW_HISTORY: usize = 64;
const MAX_PENDING_UI: usize = 64;
const VIEW_CHANNEL_CAP: usize = 32;
const MAX_STANDALONE_TICKETS: usize = 32;
const STANDALONE_TICKET_TTL: Duration = Duration::from_secs(60);
const INTERACTIVE_TICKET_TTL: Duration = Duration::from_secs(600);

struct PendingUiRequest {
    view_id: String,
    preview_id: String,
    load_id: u64,
    tx: oneshot::Sender<Result<Value, &'static str>>,
}

/// 绑定单个 `previewId` 的独立无头预览载荷（不携带生产 Token/Cookie/业务状态）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StandalonePreviewPayload {
    pub preview_id: String,
    pub mod_key: String,
    pub mod_id: String,
    pub revision: String,
    pub load_id: u64,
    pub declared_caps: Value,
    pub js_code: String,
    pub fixture_name: String,
    pub agent: Value,
    pub theme: Value,
}

#[derive(Debug, Clone)]
pub struct StandaloneMountReceipt {
    pub state: String,
    pub error: Option<String>,
}

pub struct StandaloneTicketHandle {
    pub ticket: String,
    pub receipt_rx: oneshot::Receiver<StandaloneMountReceipt>,
    pub cmd_tx: mpsc::Sender<Value>,
}

struct StandaloneTicket {
    payload: StandalonePreviewPayload,
    expires: Instant,
    reusable: bool,
    html_consumed: bool,
    bundle_consumed: bool,
    state_consumed: bool,
    state_tx: Option<oneshot::Sender<StandaloneMountReceipt>>,
    cmd_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Value>>>,
}

impl StandaloneTicket {
    fn is_expired(&self, now: Instant) -> bool {
        self.expires <= now
    }
}

/// D1：桌面内嵌 WebView 人工审阅弹窗状态（仅加载本机 `/__dev/preview.html?ticket=...`，不承载自动化与截图）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopReviewWindow {
    pub preview_id: String,
    pub mod_key: String,
    pub revision: String,
    pub title: String,
    pub url: String,
    pub ticket: String,
    pub open_seq: u64,
}

/// 宿主定向发往单个 Web 页面的预览控制通道集合（按 `viewId` 注册与清理）。
#[derive(Default)]
pub struct PreviewHub {
    views: Mutex<HashMap<String, mpsc::Sender<String>>>,
    previews: Mutex<HashMap<String, PreviewState>>,
    pending_ui: Mutex<HashMap<String, PendingUiRequest>>,
    tickets: Mutex<HashMap<String, StandaloneTicket>>,
    review_window: Mutex<Option<DesktopReviewWindow>>,
    next_review_seq: std::sync::atomic::AtomicU64,
    pub(crate) artifacts: artifacts::ArtifactStore,
}

#[derive(Clone, Debug)]
pub(super) struct PreviewInfo {
    pub(super) preview_id: String,
    pub(super) draft_id: String,
    pub(super) revision: String,
    pub(super) load_id: u64,
    pub(super) state: String,
    pub(super) visible: bool,
    pub(super) width: f64,
    pub(super) height: f64,
    pub(super) fixture: String,
    pub(super) fixture_seq: u64,
    pub(super) theme_mode: String,
    pub(super) headless: bool,
    pub(super) closed: bool,
}

#[derive(Clone)]
struct PreviewState {
    preview_id: String,
    view_id: String,
    draft_id: String,
    mod_key: String,
    revision: String,
    load_id: u64,
    state: String,
    visible: bool,
    width: f64,
    height: f64,
    fixture: String,
    fixture_seq: u64,
    theme_mode: String,
    headless: bool,
    preview_url: Option<String>,
    interactive_ticket: Option<String>,
    worktree_path: Option<String>,
    error: Option<String>,
    closed: bool,
}

impl PreviewState {
    fn snapshot(&self) -> Value {
        json!({
            "previewId": self.preview_id,
            "viewId": self.view_id,
            "draftId": self.draft_id,
            "modKey": self.mod_key,
            "revision": self.revision,
            "loadId": self.load_id,
            "mode": if self.headless { "headless" } else { "web_frame" },
            "state": self.state,
            "visible": self.visible,
            "width": self.width,
            "height": self.height,
            "fixture": self.fixture,
            "fixtureSeq": self.fixture_seq,
            "theme": self.theme_mode,
            "previewUrl": self.preview_url,
            "worktreePath": self.worktree_path,
            "error": self.error,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewReceipt {
    #[serde(rename = "type")]
    pub kind: String,
    pub preview_id: String,
    pub load_id: u64,
    pub revision: String,
    pub state: String,
    #[serde(default)]
    pub visible: bool,
    #[serde(default)]
    pub width: f64,
    #[serde(default)]
    pub height: f64,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewUiReply {
    #[serde(rename = "type")]
    pub kind: String,
    pub request_id: String,
    pub preview_id: String,
    pub load_id: u64,
    pub ok: bool,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub error: Option<String>,
}

impl PreviewHub {
    pub fn register_view(&self, view_id: &str) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel(VIEW_CHANNEL_CAP);
        self.views.lock().unwrap().insert(view_id.to_owned(), tx);
        rx
    }

    pub fn disconnect_view(&self, view_id: &str) {
        self.views.lock().unwrap().remove(view_id);
        let mut previews = self.previews.lock().unwrap();
        let mut ids = Vec::new();
        previews.retain(|_, p| {
            if p.view_id == view_id {
                ids.push(p.preview_id.clone());
                false
            } else {
                true
            }
        });
        drop(previews);
        self.revoke_tickets_for_previews(&ids);
        self.artifacts.remove_for_view(view_id);
        self.cancel_pending_ui(|req| req.view_id == view_id, "target_unavailable");
    }

    fn prune_closed_previews(previews: &mut HashMap<String, PreviewState>) {
        let mut closed_keys: Vec<(String, String)> = previews
            .iter()
            .filter(|(_, p)| p.closed)
            .map(|(k, p)| (p.preview_id.clone(), k.clone()))
            .collect();
        if closed_keys.len() <= MAX_CLOSED_PREVIEW_HISTORY {
            return;
        }
        closed_keys.sort_by(|a, b| a.0.cmp(&b.0));
        let excess = closed_keys.len() - MAX_CLOSED_PREVIEW_HISTORY;
        for (_, key) in closed_keys.into_iter().take(excess) {
            previews.remove(&key);
        }
    }

    fn cancel_pending_ui(&self, pred: impl Fn(&PendingUiRequest) -> bool, err: &'static str) {
        let mut pending = self.pending_ui.lock().unwrap();
        let keys: Vec<String> = pending
            .iter()
            .filter(|(_, req)| pred(req))
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            if let Some(req) = pending.remove(&k) {
                let _ = req.tx.send(Err(err));
            }
        }
    }

    pub(super) fn preview_info_any_view(&self, preview_id: &str) -> Option<(String, PreviewInfo)> {
        let previews = self.previews.lock().unwrap();
        let p = previews.get(preview_id).filter(|e| !e.closed)?;
        Some((
            p.view_id.clone(),
            PreviewInfo {
                preview_id: p.preview_id.clone(),
                draft_id: p.draft_id.clone(),
                revision: p.revision.clone(),
                load_id: p.load_id,
                state: p.state.clone(),
                visible: p.visible,
                width: p.width,
                height: p.height,
                fixture: p.fixture.clone(),
                fixture_seq: p.fixture_seq,
                theme_mode: p.theme_mode.clone(),
                headless: p.headless,
                closed: p.closed,
            },
        ))
    }

    pub(crate) fn open_desktop_review_window(
        &self,
        preview_id: String,
        mod_key: String,
        revision: String,
        url: String,
        ticket: String,
    ) -> DesktopReviewWindow {
        let open_seq = self
            .next_review_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let title = format!("Preview: {mod_key} ({revision})");
        let win = DesktopReviewWindow {
            preview_id,
            mod_key,
            revision,
            title,
            url,
            ticket,
            open_seq,
        };
        let prev = self.review_window.lock().unwrap().replace(win.clone());
        if let Some(old) = prev {
            self.revoke_standalone_ticket(&old.ticket);
        }
        win
    }

    pub fn desktop_review_window(&self) -> Option<DesktopReviewWindow> {
        self.review_window.lock().unwrap().clone()
    }

    pub(crate) fn has_active_previews(&self) -> bool {
        self.previews
            .lock()
            .unwrap()
            .values()
            .any(|p| !p.closed)
    }

    pub fn close_desktop_review_window(&self) -> bool {
        self.take_closed_desktop_review_ticket().is_some()
    }

    pub(crate) fn take_closed_desktop_review_ticket(&self) -> Option<String> {
        if let Some(old) = self.review_window.lock().unwrap().take() {
            self.revoke_standalone_ticket(&old.ticket);
            Some(old.ticket)
        } else {
            None
        }
    }

    fn close_review_if_matching(&self, preview_ids: &[String]) {
        let mut guard = self.review_window.lock().unwrap();
        if let Some(cur) = guard.as_ref()
            && preview_ids.contains(&cur.preview_id)
        {
            let old = guard.take().unwrap();
            drop(guard);
            self.revoke_standalone_ticket(&old.ticket);
        }
    }

    pub(super) fn preview_info(&self, view_id: &str, preview_id: &str) -> Option<PreviewInfo> {
        let previews = self.previews.lock().unwrap();
        let p = previews.get(preview_id).filter(|e| e.view_id == view_id)?;
        Some(PreviewInfo {
            preview_id: p.preview_id.clone(),
            draft_id: p.draft_id.clone(),
            revision: p.revision.clone(),
            load_id: p.load_id,
            state: p.state.clone(),
            visible: p.visible,
            width: p.width,
            height: p.height,
            fixture: p.fixture.clone(),
            fixture_seq: p.fixture_seq,
            theme_mode: p.theme_mode.clone(),
            headless: p.headless,
            closed: p.closed,
        })
    }

    pub(super) fn apply_fixture(
        &self,
        view_id: &str,
        preview_id: &str,
        name: &str,
    ) -> Result<(u64, String, u64), &'static str> {
        let Some((kind, payload)) = fixture_payload(name) else {
            return Err("invalid_params");
        };
        let (seq, revision, load_id, headless) = {
            let mut previews = self.previews.lock().unwrap();
            let entry = previews
                .get_mut(preview_id)
                .filter(|e| e.view_id == view_id && !e.closed)
                .ok_or("target_unavailable")?;
            entry.fixture_seq += 1;
            if kind == "agent" {
                entry.fixture = name.to_owned();
            } else {
                entry.theme_mode = name.to_owned();
            }
            (
                entry.fixture_seq,
                entry.revision.clone(),
                entry.load_id,
                entry.headless,
            )
        };
        if !headless {
            let msg = json!({
                "type": "ewe:dev:preview:fixture",
                "previewId": preview_id,
                "loadId": load_id,
                "fixtureSeq": seq,
                "name": name,
                "kind": kind,
                "payload": payload,
            });
            if !self.send_to_view(view_id, &msg) {
                return Err("target_unavailable");
            }
        }
        Ok((seq, revision, load_id))
    }

    /// 向已挂载预览发送定向 UI 查询/交互请求，等待带同 `requestId` 和 `loadId` 的回执。
    pub(super) async fn request_ui(
        &self,
        view_id: &str,
        preview_id: &str,
        expected_load_id: u64,
        action: &str,
        params: Value,
        wait_timeout: Duration,
    ) -> Result<Value, &'static str> {
        let request_id = format!("ui-{}", Ulid::new());
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending_ui.lock().unwrap();
            if pending.len() >= MAX_PENDING_UI {
                return Err("busy");
            }
            pending.insert(
                request_id.clone(),
                PendingUiRequest {
                    view_id: view_id.to_owned(),
                    preview_id: preview_id.to_owned(),
                    load_id: expected_load_id,
                    tx,
                },
            );
        }
        let msg = json!({
            "type": "ewe:dev:preview:ui",
            "requestId": request_id,
            "previewId": preview_id,
            "loadId": expected_load_id,
            "action": action,
            "params": params,
        });
        if !self.send_to_view(view_id, &msg) {
            self.pending_ui.lock().unwrap().remove(&request_id);
            return Err("target_unavailable");
        }
        match tokio::time::timeout(wait_timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("target_unavailable"),
            Err(_) => {
                self.pending_ui.lock().unwrap().remove(&request_id);
                Err("timeout")
            }
        }
    }

    pub fn receive_ui_reply(&self, view_id: &str, reply: PreviewUiReply) -> bool {
        if reply.kind != "ewe:dev:preview:ui:reply" {
            return false;
        }
        let mut pending = self.pending_ui.lock().unwrap();
        let Some(req) = pending.get(&reply.request_id) else {
            return false;
        };
        if req.view_id != view_id
            || req.preview_id != reply.preview_id
            || req.load_id != reply.load_id
        {
            return false;
        }
        let req = pending.remove(&reply.request_id).unwrap();
        drop(pending);
        let outcome = if reply.ok {
            Ok(reply.result)
        } else {
            Err(match reply.error.as_deref() {
                Some("stale") => "stale",
                Some("target_unavailable") => "target_unavailable",
                Some("timeout") => "timeout",
                Some("unsupported") => "unsupported",
                _ => "stale",
            })
        };
        let _ = req.tx.send(outcome);
        true
    }

    pub(crate) fn send_to_view(&self, view_id: &str, payload: &Value) -> bool {
        let tx = self.views.lock().unwrap().get(view_id).cloned();
        let Some(tx) = tx else {
            return false;
        };
        tx.try_send(payload.to_string()).is_ok()
    }

    pub fn receive_receipt(&self, view_id: &str, receipt: PreviewReceipt) -> bool {
        if receipt.kind != "ewe:dev:preview:state" {
            return false;
        }
        if !matches!(
            receipt.state.as_str(),
            "loading" | "mounted" | "error" | "runtime_error" | "closed"
        ) {
            return false;
        }
        let mut previews = self.previews.lock().unwrap();
        let Some(entry) = previews.get_mut(&receipt.preview_id) else {
            return false;
        };
        if entry.closed
            || entry.view_id != view_id
            || entry.load_id != receipt.load_id
            || entry.revision != receipt.revision
        {
            return false;
        }
        entry.state = receipt.state;
        entry.visible = receipt.visible && receipt.width > 0.0 && receipt.height > 0.0;
        entry.width = if receipt.width.is_finite() && receipt.width >= 0.0 {
            receipt.width
        } else {
            0.0
        };
        entry.height = if receipt.height.is_finite() && receipt.height >= 0.0 {
            receipt.height
        } else {
            0.0
        };
        entry.error = receipt.error.map(|e| truncate_sanitized(&e, 240));
        let closed_id = if entry.state == "closed" {
            entry.closed = true;
            entry.visible = false;
            Some(receipt.preview_id)
        } else {
            None
        };
        drop(previews);
        if let Some(id) = closed_id {
            self.artifacts.remove_for_preview(&id);
        }
        true
    }

    pub(super) fn panel_summaries(&self) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .previews
            .lock()
            .unwrap()
            .values()
            .filter(|p| !p.closed)
            .map(PreviewState::snapshot)
            .collect();
        out.sort_by(|a, b| a["previewId"].as_str().cmp(&b["previewId"].as_str()));
        out
    }

    pub(crate) fn close_for_view(&self, view_id: &str) {
        let ids: Vec<String> = {
            let mut previews = self.previews.lock().unwrap();
            let mut closed = Vec::new();
            for p in previews.values_mut() {
                if p.view_id == view_id && !p.closed {
                    p.closed = true;
                    p.state = "closed".into();
                    p.visible = false;
                    closed.push(p.preview_id.clone());
                }
            }
            Self::prune_closed_previews(&mut previews);
            closed
        };
        for preview_id in &ids {
            let _ = self.send_to_view(
                view_id,
                &json!({"type":"ewe:dev:preview:close","previewId":preview_id}),
            );
        }
        self.revoke_tickets_for_previews(&ids);
        self.close_review_if_matching(&ids);
        self.artifacts.remove_for_view(view_id);
        self.cancel_pending_ui(|req| req.view_id == view_id, "target_unavailable");
    }

    pub(crate) fn close_for_draft(&self, view_id: &str, draft_id: &str) {
        let ids: Vec<String> = {
            let mut previews = self.previews.lock().unwrap();
            let mut closed = Vec::new();
            for p in previews.values_mut() {
                if p.view_id == view_id && p.draft_id == draft_id && !p.closed {
                    p.closed = true;
                    p.state = "closed".into();
                    p.visible = false;
                    closed.push(p.preview_id.clone());
                }
            }
            Self::prune_closed_previews(&mut previews);
            closed
        };
        for preview_id in &ids {
            let _ = self.send_to_view(
                view_id,
                &json!({"type":"ewe:dev:preview:close","previewId":preview_id}),
            );
        }
        self.revoke_tickets_for_previews(&ids);
        self.close_review_if_matching(&ids);
        self.artifacts.remove_for_previews(&ids);
        self.cancel_pending_ui(
            |req| req.view_id == view_id && ids.contains(&req.preview_id),
            "target_unavailable",
        );
    }

    pub(crate) fn close_all(&self) {
        let pairs: Vec<(String, String)> = {
            let mut previews = self.previews.lock().unwrap();
            let closed: Vec<(String, String)> = previews
                .values()
                .filter(|p| !p.closed)
                .map(|p| (p.view_id.clone(), p.preview_id.clone()))
                .collect();
            previews.clear();
            closed
        };
        for (view_id, preview_id) in pairs {
            let _ = self.send_to_view(
                &view_id,
                &json!({"type":"ewe:dev:preview:close","previewId":preview_id}),
            );
        }
        self.close_desktop_review_window();
        self.tickets.lock().unwrap().clear();
        self.artifacts.clear_all();
        self.cancel_pending_ui(|_| true, "target_unavailable");
    }

    /// 签发绑定单个 `previewId` 的一次性短效 Ticket，供 `/__dev/preview.html`、`/__dev/preview.bundle.js`、`/__dev/preview.state` 与 `/__dev/preview.cmd` 使用。
    pub fn issue_standalone_ticket(
        &self,
        payload: StandalonePreviewPayload,
    ) -> Result<StandaloneTicketHandle, &'static str> {
        self.issue_standalone_ticket_with_options(payload, false)
    }

    /// 签发独立预览 Ticket；`reusable = true` 时允许在 10 分钟 TTL 内重复刷新浏览器打开审阅，直到显式撤销或过期。
    pub fn issue_standalone_ticket_with_options(
        &self,
        payload: StandalonePreviewPayload,
        reusable: bool,
    ) -> Result<StandaloneTicketHandle, &'static str> {
        let mut raw = [0u8; 24];
        getrandom::fill(&mut raw).map_err(|_| "denied")?;
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| !t.is_expired(now));
        if tickets.len() >= MAX_STANDALONE_TICKETS {
            return Err("busy");
        }
        let (tx, rx) = oneshot::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let ttl = if reusable {
            INTERACTIVE_TICKET_TTL
        } else {
            STANDALONE_TICKET_TTL
        };
        tickets.insert(
            token.clone(),
            StandaloneTicket {
                payload,
                expires: now + ttl,
                reusable,
                html_consumed: false,
                bundle_consumed: false,
                state_consumed: false,
                state_tx: Some(tx),
                cmd_rx: Arc::new(tokio::sync::Mutex::new(cmd_rx)),
            },
        );
        Ok(StandaloneTicketHandle {
            ticket: token,
            receipt_rx: rx,
            cmd_tx,
        })
    }

    /// 消费 HTML 票据（一次性票据仅可读一次；`reusable` 审阅票据可在 TTL 内刷新复用）。
    pub fn take_standalone_html(&self, token: &str) -> Option<StandalonePreviewPayload> {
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
    pub fn take_standalone_bundle(&self, token: &str) -> Option<String> {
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

    /// 一次性接收独立预览页的挂载终态回执（`/__dev/preview.state`）。
    pub fn receive_standalone_state(
        &self,
        token: &str,
        state: String,
        error: Option<String>,
    ) -> bool {
        if !matches!(
            state.as_str(),
            "mounted" | "error" | "runtime_error" | "runtime_not_ready"
        ) {
            return false;
        }
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| !t.is_expired(now));
        let Some(entry) = tickets.get_mut(token) else {
            return false;
        };
        if entry.state_consumed || entry.is_expired(now) {
            return false;
        }
        entry.state_consumed = true;
        let tx = entry.state_tx.take();
        drop(tickets);
        if let Some(tx) = tx {
            let _ = tx.send(StandaloneMountReceipt {
                state,
                error: error.map(|e| truncate_sanitized(&e, 240)),
            });
        }
        true
    }

    /// 获取绑定到有效 ticket 的宿主下发固定夹具命令接收端（供 `/__dev/preview.cmd` 长轮询使用）。
    pub fn standalone_cmd_rx(
        &self,
        token: &str,
    ) -> Option<Arc<tokio::sync::Mutex<mpsc::Receiver<Value>>>> {
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| !t.is_expired(now));
        tickets.get(token).map(|e| e.cmd_rx.clone())
    }

    pub fn revoke_standalone_ticket(&self, token: &str) {
        self.tickets.lock().unwrap().remove(token);
    }

    fn revoke_tickets_for_previews(&self, preview_ids: &[String]) {
        if preview_ids.is_empty() {
            return;
        }
        self.tickets
            .lock()
            .unwrap()
            .retain(|_, t| !preview_ids.iter().any(|id| id == &t.payload.preview_id));
    }

    /// 构造供独立无头预览使用的载荷（使用指定夹具与主题覆盖，不依赖生产页面状态）。
    pub fn build_standalone_payload(
        preview_id: String,
        mod_key: String,
        revision: String,
        load_id: u64,
        declared_caps: Value,
        js_code: String,
        agent_fixture: &str,
        theme_fixture: &str,
    ) -> Result<StandalonePreviewPayload, &'static str> {
        let Some(("agent", agent)) = fixture_payload(agent_fixture) else {
            return Err("invalid_params");
        };
        let Some(("theme", theme)) = fixture_payload(theme_fixture) else {
            return Err("invalid_params");
        };
        Ok(StandalonePreviewPayload {
            preview_id,
            mod_id: format!("mod.local.{mod_key}"),
            mod_key,
            revision,
            load_id,
            declared_caps,
            js_code,
            fixture_name: agent_fixture.to_owned(),
            agent,
            theme,
        })
    }

    /// 为独立无头预览构造 CDP 网络白名单：仅放行当前端口的 `/__dev/` 与 `/nsh/`。
    pub fn standalone_fetch_policy(port: u16) -> cdp::FetchPolicy {
        cdp::FetchPolicy::loopback(
            port,
            vec![
                "/__dev/preview.html".into(),
                "/__dev/preview.bundle.js".into(),
                "/__dev/preview.state".into(),
                "/__dev/preview.cmd".into(),
                "/nsh/".into(),
            ],
        )
    }
}

fn truncate_sanitized(raw: &str, max: usize) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

/// 生成固定的虚构会话夹具（绝不引用生产会话、路径或凭据）。
pub(super) fn fixture_payload(name: &str) -> Option<(&'static str, Value)> {
    let make_session = |idx: usize, title: &str| {
        json!({
            "id": format!("fixture-session-{idx}"),
            "title": title,
            "updated_at": 1_700_000_000_000u64 + idx as u64 * 1000,
            "messages": [],
            "pending_permissions": [],
        })
    };
    match name {
        "two-sessions" => {
            let s1 = make_session(1, "示例会话 1");
            let s2 = make_session(2, "示例会话 2");
            Some((
                "agent",
                json!({
                    "activeConversationId": "fixture-session-1",
                    "conversation": s1,
                    "sessions": [s1, s2],
                }),
            ))
        }
        "three-sessions" => {
            let s1 = make_session(1, "示例会话 1");
            let s2 = make_session(2, "示例会话 2");
            let s3 = make_session(3, "示例会话 3");
            Some((
                "agent",
                json!({
                    "activeConversationId": "fixture-session-1",
                    "conversation": s1,
                    "sessions": [s1, s2, s3],
                }),
            ))
        }
        "empty-sessions" => Some((
            "agent",
            json!({
                "activeConversationId": "",
                "conversation": null,
                "sessions": [],
            }),
        )),
        "theme-light" => Some(("theme", fixture_theme(false))),
        "theme-dark" => Some(("theme", fixture_theme(true))),
        _ => None,
    }
}

fn fixture_theme(is_dark: bool) -> Value {
    let tokens = if is_dark {
        json!({
            "background": "#151515",
            "canvas": "#151515",
            "chrome": "#1c1c1c",
            "surface": "#222222",
            "popover": "#242424",
            "raised": "#2a2a2a",
            "hover": "#2f2f2f",
            "selected": "#343434",
            "border": "#333333",
            "input": "#1f1f1f",
            "foreground": "#f0efec",
            "muted": "#a7a6a1",
            "dim": "#7c7b77",
            "accent": "#d97757",
            "accent_foreground": "#ffffff",
            "solid": "#f0efec",
            "solid_foreground": "#151515",
            "selection": "#3a2c26",
            "working": "#d97757",
            "blocked": "#f59e0b",
            "done": "#22c55e",
            "idle": "#7c7b77",
            "unknown": "#7c7b77",
        })
    } else {
        json!({
            "background": "#f7f6f3",
            "canvas": "#f7f6f3",
            "chrome": "#efede8",
            "surface": "#ffffff",
            "popover": "#ffffff",
            "raised": "#f2f0eb",
            "hover": "#e8e5de",
            "selected": "#e0ddd5",
            "border": "#dcd8cf",
            "input": "#ffffff",
            "foreground": "#1c1b18",
            "muted": "#66645e",
            "dim": "#8e8b84",
            "accent": "#c86443",
            "accent_foreground": "#ffffff",
            "solid": "#1c1b18",
            "solid_foreground": "#f7f6f3",
            "selection": "#f3dfd6",
            "working": "#c86443",
            "blocked": "#d97706",
            "done": "#16a34a",
            "idle": "#8e8b84",
            "unknown": "#8e8b84",
        })
    };
    json!({
        "name": if is_dark { "preview-dark" } else { "preview-light" },
        "is_dark": is_dark,
        "source": "fixture",
        "tokens": tokens,
    })
}

impl Service {
    pub(super) fn preview(
        &self,
        view: &str,
        token: Option<&str>,
        method: &str,
        p: &Value,
    ) -> RpcResult {
        if method == "dev.preview.worktree" {
            return self.preview_worktree(view, token, p);
        }
        let expected = match method {
            "dev.preview.open" => &["viewId", "operationId", "draftId", "revision"][..],
            "dev.preview.status" => &["viewId", "previewId"],
            "dev.preview.close" => &["viewId", "operationId", "previewId"],
            "dev.fixture.apply" => &["viewId", "operationId", "previewId", "name"],
            _ => return Err("unsupported"),
        };
        if p.as_object().is_none_or(|obj| {
            obj.len() != expected.len() || !expected.iter().all(|k| p[*k].is_string())
        }) {
            return Err("invalid_params");
        }
        let workspace: Option<Arc<Mutex<drafts::Workspace>>> = {
            let ctl = self.control.lock().unwrap();
            let grant = ctl.grant(view, token, std::time::Instant::now())?;
            if grant.preview && drafts::is_draft_slot(&grant.block) {
                Some(grant.workspace.clone().ok_or("denied")?)
            } else if self.ctx.dev_defaults
                && matches!(method, "dev.preview.status" | "dev.preview.close")
            {
                None
            } else {
                return Err("denied");
            }
        };
        if !self.obs.lock().unwrap().connected(view) {
            return Err("target_unavailable");
        }

        // `--dev-defaults` 的 inspect-only 授权仅允许查询/关闭 worktree 预览，不允许触碰草稿预览。
        if workspace.is_none() {
            let preview_id = p["previewId"].as_str().ok_or("invalid_params")?;
            let previews = self.previews.previews.lock().unwrap();
            if let Some(entry) = previews.get(preview_id).filter(|e| e.view_id == view)
                && entry.worktree_path.is_none()
            {
                return Err("denied");
            }
        }

        let op_id = if method == "dev.preview.status" {
            None
        } else {
            let id = p["operationId"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .ok_or("invalid_params")?;
            if let Some(ref ws) = workspace {
                let sig = drafts::operation_signature(method, p)?;
                if let Some(prior) = drafts::begin_operation(ws, id, sig)? {
                    return prior;
                }
            }
            Some(id)
        };

        let result = match method {
            "dev.preview.open" => {
                let ws = workspace.as_ref().ok_or("denied")?;
                self.preview_open(ws, view, p)
            }
            "dev.preview.status" => self.preview_status(view, p),
            "dev.preview.close" => self.preview_close(view, p),
            "dev.fixture.apply" => self.fixture_apply(view, p),
            _ => Err("unsupported"),
        };

        if let (Some(ws), Some(id)) = (workspace.as_ref(), op_id) {
            drafts::finish_operation(ws, id, &result);
        }
        result
    }

    fn preview_open(
        &self,
        workspace: &Mutex<drafts::Workspace>,
        view: &str,
        p: &Value,
    ) -> RpcResult {
        if !self.is_web_runtime_ready() {
            return Err("runtime_not_ready");
        }
        let draft_id = p["draftId"].as_str().ok_or("invalid_params")?;
        let revision = p["revision"].as_str().ok_or("invalid_params")?;
        let candidate = drafts::load_checked_candidate(self, workspace, draft_id, revision)?;

        let active_count = self
            .previews
            .previews
            .lock()
            .unwrap()
            .values()
            .filter(|pr| pr.view_id == view && !pr.closed)
            .count();
        if active_count >= MAX_PREVIEWS_PER_GRANT {
            return Err("busy");
        }

        let preview_id = format!("p-{}", Ulid::new());
        let load_id = 1u64;
        let (_, initial_agent) = fixture_payload("two-sessions").unwrap();
        let initial_theme = fixture_theme(true);
        let headless = !self.is_web_view(view);

        let (preview_url, interactive_ticket) = self
            .issue_interactive_preview_url(
                &preview_id,
                &candidate.mod_key,
                revision,
                load_id,
                candidate.declared_caps.clone(),
                candidate.js_code.clone(),
                "two-sessions",
                "theme-dark",
            )
            .map(|(url, ticket)| (Some(url), Some(ticket)))
            .unwrap_or((None, None));

        let entry = PreviewState {
            preview_id: preview_id.clone(),
            view_id: view.to_owned(),
            draft_id: draft_id.to_owned(),
            mod_key: candidate.mod_key.clone(),
            revision: revision.to_owned(),
            load_id,
            state: if headless {
                "ready".into()
            } else {
                "loading".into()
            },
            visible: false,
            width: if headless { 360.0 } else { 0.0 },
            height: if headless { 640.0 } else { 0.0 },
            fixture: "two-sessions".into(),
            fixture_seq: 1,
            theme_mode: "theme-dark".into(),
            headless,
            preview_url,
            interactive_ticket,
            worktree_path: None,
            error: None,
            closed: false,
        };
        let snap = entry.snapshot();
        self.previews
            .previews
            .lock()
            .unwrap()
            .insert(preview_id.clone(), entry);

        if !headless {
            let open_msg = json!({
                "type": "ewe:dev:preview:open",
                "previewId": preview_id,
                "draftId": draft_id,
                "modKey": candidate.mod_key,
                "modId": format!("mod.local.{}", candidate.mod_key),
                "revision": revision,
                "loadId": load_id,
                "declaredCaps": candidate.declared_caps,
                "jsCode": candidate.js_code,
                "fixture": {
                    "name": "two-sessions",
                    "seq": 1,
                    "agent": initial_agent,
                    "theme": initial_theme,
                },
            });
            if !self.previews.send_to_view(view, &open_msg) {
                self.previews.previews.lock().unwrap().remove(&preview_id);
                return Err("target_unavailable");
            }
        }
        self.obs.lock().unwrap().draft_event(
            view,
            drafts::SLOT,
            drafts::SLOT,
            "preview.opened",
            Some(revision),
        );
        Ok(snap)
    }

    fn preview_status(&self, view: &str, p: &Value) -> RpcResult {
        let preview_id = p["previewId"].as_str().ok_or("invalid_params")?;
        let previews = self.previews.previews.lock().unwrap();
        let entry = previews
            .get(preview_id)
            .filter(|e| e.view_id == view)
            .ok_or("target_unavailable")?;
        Ok(entry.snapshot())
    }

    fn preview_close(&self, view: &str, p: &Value) -> RpcResult {
        let preview_id = p["previewId"].as_str().ok_or("invalid_params")?;
        let (revision, headless, interactive_ticket, snap) = {
            let mut previews = self.previews.previews.lock().unwrap();
            let entry = previews
                .get_mut(preview_id)
                .filter(|e| e.view_id == view)
                .ok_or("target_unavailable")?;
            entry.closed = true;
            entry.state = "closed".into();
            entry.visible = false;
            entry.preview_url = None;
            let ticket = entry.interactive_ticket.take();
            let res = (entry.revision.clone(), entry.headless, ticket, entry.snapshot());
            PreviewHub::prune_closed_previews(&mut previews);
            res
        };
        if let Some(ticket) = interactive_ticket {
            if let Some(worker) = self.preview_worker() {
                worker.revoke_ticket(&ticket);
            }
            self.previews.revoke_standalone_ticket(&ticket);
        }
        if !headless {
            let _ = self.previews.send_to_view(
                view,
                &json!({"type":"ewe:dev:preview:close","previewId":preview_id}),
            );
        }
        self.previews
            .revoke_tickets_for_previews(&[preview_id.to_owned()]);
        self.previews.artifacts.remove_for_preview(preview_id);
        self.previews.cancel_pending_ui(
            |req| req.view_id == view && req.preview_id == preview_id,
            "target_unavailable",
        );
        self.obs.lock().unwrap().draft_event(
            view,
            drafts::SLOT,
            drafts::SLOT,
            "preview.closed",
            Some(&revision),
        );
        self.shutdown_preview_worker_if_idle();
        Ok(snap)
    }

    fn fixture_apply(&self, view: &str, p: &Value) -> RpcResult {
        let preview_id = p["previewId"].as_str().ok_or("invalid_params")?;
        let name = p["name"].as_str().ok_or("invalid_params")?;
        let (seq, revision, load_id) = self.previews.apply_fixture(view, preview_id, name)?;
        self.obs.lock().unwrap().draft_event(
            view,
            drafts::SLOT,
            drafts::SLOT,
            "fixture.sent",
            Some(&revision),
        );
        Ok(json!({
            "previewId": preview_id,
            "revision": revision,
            "loadId": load_id,
            "name": name,
            "fixtureSeq": seq,
            "sent": true,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn issue_interactive_preview_url(
        &self,
        preview_id: &str,
        mod_key: &str,
        revision: &str,
        load_id: u64,
        declared_caps: Value,
        js_code: String,
        agent_fixture: &str,
        theme_fixture: &str,
    ) -> Result<(String, String), &'static str> {
        if !self.has_web_preview() {
            return Err("unsupported");
        }
        let payload = PreviewHub::build_standalone_payload(
            preview_id.to_owned(),
            mod_key.to_owned(),
            revision.to_owned(),
            load_id,
            declared_caps,
            js_code,
            agent_fixture,
            theme_fixture,
        )?;
        let (port, handle) = if let Some(addr) = self.web_addr() {
            if !addr.ip().is_loopback() {
                return Err("denied");
            }
            let handle = self
                .previews
                .issue_standalone_ticket_with_options(payload, true)?;
            (addr.port(), handle)
        } else if let Some(worker) = self.preview_worker() {
            let public = self.public.lock().unwrap().clone();
            worker.issue_ticket_with_options_sync(
                &self.ctx.cache_dir,
                public.as_deref(),
                payload,
                true,
            )?
        } else {
            return Err("unsupported");
        };
        let url = format!(
            "http://127.0.0.1:{port}/__dev/preview.html?ticket={}",
            handle.ticket
        );
        Ok((url, handle.ticket))
    }

    /// 编译指定 Git worktree 中的单个默认 Mod（`defaults/mods/<modKey>` 或 `defaults/frame/<screen>`），
    /// 并通过 `_dev-preview` / loopback Web 签发断网隔离的临时审阅链接 `previewUrl`（10 分钟有效，不触碰生产会话）。
    fn preview_worktree(&self, view: &str, token: Option<&str>, p: &Value) -> RpcResult {
        let obj = p.as_object().ok_or("invalid_params")?;
        let allowed_keys = [
            "viewId",
            "worktreePath",
            "modKey",
            "fixture",
            "theme",
            "operationId",
        ];
        if obj.keys().any(|k| !allowed_keys.contains(&k.as_str())) {
            return Err("invalid_params");
        }
        let worktree_raw = obj
            .get("worktreePath")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("invalid_params")?;
        let mod_key = obj
            .get("modKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("invalid_params")?;
        let agent_fixture = obj
            .get("fixture")
            .and_then(Value::as_str)
            .unwrap_or("two-sessions");
        let theme_fixture = obj
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("theme-dark");

        // 鉴权：需持有效授权令牌（`--dev-defaults` 模式允许 `inspect` 范围触发只读 worktree 预览；用户模式需 `preview` 范围）
        {
            let ctl = self.control.lock().unwrap();
            let grant = ctl.grant(view, token, Instant::now())?;
            if !self.ctx.dev_defaults && !grant.preview {
                return Err("denied");
            }
        }
        if !self.obs.lock().unwrap().connected(view) {
            return Err("target_unavailable");
        }
        if !self.is_web_runtime_ready() {
            return Err("runtime_not_ready");
        }
        if !self.has_web_preview() {
            return Err("unsupported");
        }

        let worktree_root = resolve_registered_worktree(std::path::Path::new(worktree_raw))
            .ok_or("denied")?;
        let mod_dir = resolve_worktree_mod_dir(&worktree_root, mod_key).ok_or("invalid_params")?;
        let fp = ewe_shell::mods::sync::fingerprint_dir(&mod_dir).map_err(|_| "invalid_params")?;
        let revision = format!("wt-{}", &fp[..fp.len().min(12)]);
        let folder_name = mod_key.strip_prefix("frame/").unwrap_or(mod_key);
        let bundled = tokio::runtime::Handle::current()
            .block_on(ewe_shell::mods::builder::bundle_mod_dir(
                folder_name,
                &mod_dir,
                1,
            ))
            .map_err(|_| "build_failed")?;

        let active_count = self
            .previews
            .previews
            .lock()
            .unwrap()
            .values()
            .filter(|pr| pr.view_id == view && !pr.closed)
            .count();
        if active_count >= MAX_PREVIEWS_PER_GRANT {
            return Err("busy");
        }

        let preview_id = format!("p-wt-{}", Ulid::new());
        let load_id = 1u64;
        let (preview_url, ticket) = self.issue_interactive_preview_url(
            &preview_id,
            mod_key,
            &revision,
            load_id,
            json!({ "host": bundled.declared_caps }),
            bundled.js_code,
            agent_fixture,
            theme_fixture,
        )?;

        let entry = PreviewState {
            preview_id: preview_id.clone(),
            view_id: view.to_owned(),
            draft_id: "worktree".into(),
            mod_key: mod_key.to_owned(),
            revision: revision.clone(),
            load_id,
            state: "ready".into(),
            visible: false,
            width: 380.0,
            height: 680.0,
            fixture: agent_fixture.to_owned(),
            fixture_seq: 1,
            theme_mode: theme_fixture.to_owned(),
            headless: true,
            preview_url: Some(preview_url),
            interactive_ticket: Some(ticket),
            worktree_path: Some(worktree_root.to_string_lossy().into_owned()),
            error: None,
            closed: false,
        };
        let snap = entry.snapshot();
        self.previews
            .previews
            .lock()
            .unwrap()
            .insert(preview_id, entry);
        Ok(snap)
    }

    /// 通过独立 `/__dev/preview.html?ticket=...` 与无头 CDP 打开隔离预览页，返回可在同实例推送固定夹具的会话。
    pub(super) async fn open_headless_preview_session(
        &self,
        payload: StandalonePreviewPayload,
        viewport: cdp::Viewport,
    ) -> Result<HeadlessPreviewSession, HeadlessOpenError> {
        if !self.is_web_runtime_ready() {
            return Err(HeadlessOpenError::RuntimeNotReady);
        }
        let (port, handle, worker) = if let Some(addr) = self.web_addr() {
            if !addr.ip().is_loopback() {
                return Err(HeadlessOpenError::Rpc("denied"));
            }
            let handle = self
                .previews
                .issue_standalone_ticket(payload)
                .map_err(HeadlessOpenError::Rpc)?;
            (addr.port(), handle, None)
        } else if let Some(worker) = self.preview_worker() {
            let public = self.public.lock().unwrap().clone();
            let (port, handle) = worker
                .issue_ticket(&self.ctx.cache_dir, public.as_deref(), payload)
                .await
                .map_err(HeadlessOpenError::Rpc)?;
            (port, handle, Some(worker))
        } else {
            return Err(HeadlessOpenError::Rpc("target_unavailable"));
        };

        let ticket = handle.ticket;
        let revoke = |worker: &Option<Arc<PreviewWorkerManager>>, ticket: &str| {
            if let Some(w) = worker {
                w.revoke_ticket(ticket);
            } else {
                self.previews.revoke_standalone_ticket(ticket);
            }
        };
        let policy = PreviewHub::standalone_fetch_policy(port);
        let page = match self.cdp.open_isolated_page(policy, viewport).await {
            Ok(page) => page,
            Err(err) => {
                revoke(&worker, &ticket);
                return Err(match err {
                    cdp::CdpError::BrowserNotFound | cdp::CdpError::DebuggingDisabled(_) => {
                        HeadlessOpenError::Unsupported
                    }
                    other => HeadlessOpenError::Rpc(other.kind()),
                });
            }
        };
        let url = format!("http://127.0.0.1:{port}/__dev/preview.html?ticket={ticket}");
        if let Err(err) = page.navigate(&url).await {
            revoke(&worker, &ticket);
            let _ = page.close().await;
            return Err(HeadlessOpenError::Rpc(err.kind()));
        }
        let mount_res = match tokio::time::timeout(Duration::from_secs(10), handle.receipt_rx).await
        {
            Ok(Ok(receipt)) => match receipt.state.as_str() {
                "mounted" => Ok(()),
                "runtime_not_ready" => Err(HeadlessOpenError::RuntimeNotReady),
                _ => Err(HeadlessOpenError::MountFailed {
                    state: receipt.state,
                    error: receipt.error,
                    diagnostics: page.diagnostics(),
                }),
            },
            Ok(Err(_)) => Err(HeadlessOpenError::Rpc("stale")),
            Err(_) => Err(HeadlessOpenError::MountTimeout {
                diagnostics: page.diagnostics(),
            }),
        };
        if let Err(err) = mount_res {
            revoke(&worker, &ticket);
            let _ = page.close().await;
            return Err(err);
        }
        Ok(HeadlessPreviewSession {
            page: Some(page),
            previews: self.previews.clone(),
            worker,
            ticket,
            cmd_tx: Some(handle.cmd_tx),
            fixture_seq: 1,
        })
    }

    /// 通过独立 `/__dev/preview.html?ticket=...` 与无头 CDP 打开隔离预览页（单次截图便捷入口）。
    pub(super) async fn open_headless_preview(
        &self,
        payload: StandalonePreviewPayload,
        viewport: cdp::Viewport,
    ) -> Result<HeadlessPreviewSession, &'static str> {
        self.open_headless_preview_session(payload, viewport)
            .await
            .map_err(HeadlessOpenError::into_rpc)
    }
}

pub(super) enum HeadlessOpenError {
    Unsupported,
    RuntimeNotReady,
    MountFailed {
        state: String,
        error: Option<String>,
        diagnostics: Vec<cdp::BrowserDiagnostic>,
    },
    MountTimeout {
        diagnostics: Vec<cdp::BrowserDiagnostic>,
    },
    Rpc(&'static str),
}

impl HeadlessOpenError {
    pub(super) fn into_rpc(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::RuntimeNotReady => "runtime_not_ready",
            Self::MountFailed { .. } => "target_unavailable",
            Self::MountTimeout { .. } => "timeout",
            Self::Rpc(k) => k,
        }
    }
}

pub(super) struct HeadlessPreviewSession {
    page: Option<cdp::CdpPage>,
    previews: Arc<PreviewHub>,
    worker: Option<Arc<PreviewWorkerManager>>,
    ticket: String,
    cmd_tx: Option<mpsc::Sender<Value>>,
    fixture_seq: u64,
}

impl HeadlessPreviewSession {
    pub(super) fn page(&self) -> &cdp::CdpPage {
        self.page.as_ref().expect("headless session already closed")
    }

    pub(super) async fn apply_fixture(&mut self, name: &str) -> Result<u64, &'static str> {
        let Some((kind, payload)) = fixture_payload(name) else {
            return Err("invalid_params");
        };
        let Some(tx) = &self.cmd_tx else {
            return Err("stale");
        };
        self.fixture_seq += 1;
        let msg = json!({
            "type": "fixture",
            "seq": self.fixture_seq,
            "name": name,
            "kind": kind,
            "payload": payload,
        });
        tx.send(msg).await.map_err(|_| "stale")?;
        Ok(self.fixture_seq)
    }

    pub(super) async fn close(mut self) {
        self.cmd_tx.take();
        if let Some(worker) = &self.worker {
            worker.revoke_ticket(&self.ticket);
        } else {
            self.previews.revoke_standalone_ticket(&self.ticket);
        }
        if let Some(page) = self.page.take() {
            let _ = page.close().await;
        }
    }
}

impl Drop for HeadlessPreviewSession {
    fn drop(&mut self) {
        self.cmd_tx.take();
        if let Some(worker) = &self.worker {
            worker.revoke_ticket(&self.ticket);
        } else {
            self.previews.revoke_standalone_ticket(&self.ticket);
        }
    }
}

fn validate_safe_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= 64
        && !seg.starts_with('.')
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn resolve_worktree_mod_dir(
    worktree_root: &std::path::Path,
    mod_key: &str,
) -> Option<std::path::PathBuf> {
    let dir = if let Some(screen) = mod_key.strip_prefix("frame/") {
        if !validate_safe_segment(screen) {
            return None;
        }
        worktree_root.join("defaults").join("frame").join(screen)
    } else {
        if !validate_safe_segment(mod_key) {
            return None;
        }
        worktree_root.join("defaults").join("mods").join(mod_key)
    };
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    if !dir.join("mod.json").is_file() {
        return None;
    }
    let canon_root = worktree_root.canonicalize().ok()?;
    let canon_dir = dir.canonicalize().ok()?;
    if !canon_dir.starts_with(&canon_root) {
        return None;
    }
    Some(canon_dir)
}

/// 校验传入路径是否为当前 Git 仓库已注册的 worktree（包含主工作树），防止读取仓库外任意目录。
fn resolve_registered_worktree(candidate: &std::path::Path) -> Option<std::path::PathBuf> {
    let canon_target = candidate.canonicalize().ok()?;
    if !canon_target.is_dir() || !canon_target.join("defaults").is_dir() {
        return None;
    }
    let repo_anchor = std::env::current_dir().ok()?;
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo_anchor)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    for line in stdout.lines() {
        if let Some(wt) = line.strip_prefix("worktree ") {
            if let Ok(canon_wt) = std::path::Path::new(wt.trim()).canonicalize()
                && canon_wt == canon_target
            {
                return Some(canon_target);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_whitelist_returns_isolated_synthetic_data() {
        let (kind, two) = fixture_payload("two-sessions").unwrap();
        assert_eq!(kind, "agent");
        assert_eq!(two["sessions"].as_array().unwrap().len(), 2);

        let (_, three) = fixture_payload("three-sessions").unwrap();
        assert_eq!(three["sessions"].as_array().unwrap().len(), 3);

        let (_, empty) = fixture_payload("empty-sessions").unwrap();
        assert_eq!(empty["sessions"].as_array().unwrap().len(), 0);

        let (tkind, light) = fixture_payload("theme-light").unwrap();
        assert_eq!(tkind, "theme");
        assert_eq!(light["is_dark"], false);
        assert!(fixture_payload("unknown-fixture").is_none());
    }

    #[test]
    fn receipt_ignores_wrong_view_load_or_revision() {
        let hub = PreviewHub::default();
        hub.previews.lock().unwrap().insert(
            "p-1".into(),
            PreviewState {
                preview_id: "p-1".into(),
                view_id: "v-1".into(),
                draft_id: "d-1".into(),
                mod_key: "stats".into(),
                revision: "r-1".into(),
                load_id: 1,
                state: "loading".into(),
                visible: false,
                width: 0.0,
                height: 0.0,
                fixture: "two-sessions".into(),
                fixture_seq: 1,
                theme_mode: "theme-dark".into(),
                headless: false,
                preview_url: None,
                interactive_ticket: None,
                worktree_path: None,
                error: None,
                closed: false,
            },
        );
        let wrong_view = PreviewReceipt {
            kind: "ewe:dev:preview:state".into(),
            preview_id: "p-1".into(),
            load_id: 1,
            revision: "r-1".into(),
            state: "mounted".into(),
            visible: true,
            width: 300.0,
            height: 400.0,
            error: None,
        };
        assert!(!hub.receive_receipt("v-2", wrong_view));
        let ok = PreviewReceipt {
            kind: "ewe:dev:preview:state".into(),
            preview_id: "p-1".into(),
            load_id: 1,
            revision: "r-1".into(),
            state: "mounted".into(),
            visible: true,
            width: 300.0,
            height: 400.0,
            error: None,
        };
        assert!(hub.receive_receipt("v-1", ok));
        let snap = hub.previews.lock().unwrap()["p-1"].snapshot();
        assert_eq!(snap["state"], "mounted");
        assert_eq!(snap["visible"], true);
    }

    #[tokio::test]
    async fn ui_request_checks_view_and_load_id_and_cancels_on_disconnect() {
        let hub = Arc::new(PreviewHub::default());
        let mut rx = hub.register_view("v-1");

        let hub_clone = hub.clone();
        let task = tokio::spawn(async move {
            hub_clone
                .request_ui(
                    "v-1",
                    "p-1",
                    2,
                    "query",
                    json!({"testId": "session-count"}),
                    Duration::from_secs(2),
                )
                .await
        });

        let outbound: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        let req_id = outbound["requestId"].as_str().unwrap().to_owned();
        assert_eq!(outbound["type"], "ewe:dev:preview:ui");
        assert_eq!(outbound["loadId"], 2);

        // 错误 view 或旧 loadId 的回执必须被忽略
        assert!(!hub.receive_ui_reply(
            "v-2",
            PreviewUiReply {
                kind: "ewe:dev:preview:ui:reply".into(),
                request_id: req_id.clone(),
                preview_id: "p-1".into(),
                load_id: 2,
                ok: true,
                result: json!({"matchCount": 1}),
                error: None,
            },
        ));
        assert!(!hub.receive_ui_reply(
            "v-1",
            PreviewUiReply {
                kind: "ewe:dev:preview:ui:reply".into(),
                request_id: req_id.clone(),
                preview_id: "p-1".into(),
                load_id: 1,
                ok: true,
                result: json!({"matchCount": 1}),
                error: None,
            },
        ));
        assert!(hub.receive_ui_reply(
            "v-1",
            PreviewUiReply {
                kind: "ewe:dev:preview:ui:reply".into(),
                request_id: req_id,
                preview_id: "p-1".into(),
                load_id: 2,
                ok: true,
                result: json!({"matchCount": 1, "node": {"text": "会话 2"}}),
                error: None,
            },
        ));
        let res = task.await.unwrap().unwrap();
        assert_eq!(res["node"]["text"], "会话 2");

        // 视图断开时立即取消未决 UI 请求
        let hub_clone2 = hub.clone();
        let pending = tokio::spawn(async move {
            hub_clone2
                .request_ui("v-1", "p-1", 2, "tree", json!({}), Duration::from_secs(5))
                .await
        });
        let _ = rx.recv().await.unwrap();
        hub.disconnect_view("v-1");
        assert_eq!(pending.await.unwrap(), Err("target_unavailable"));
    }

    #[test]
    fn standalone_ticket_is_one_time_bound_and_fetch_policy_restricts_scope() {
        let hub = PreviewHub::default();
        let payload = PreviewHub::build_standalone_payload(
            "p-9".into(),
            "session-stats".into(),
            "r-9".into(),
            1,
            json!({"host": ["v1.agent.active.get"]}),
            "export default function() {}".into(),
            "two-sessions",
            "theme-dark",
        )
        .unwrap();

        let mut handle = hub.issue_standalone_ticket(payload).unwrap();
        let ticket = handle.ticket;
        assert_eq!(ticket.len(), 48);

        // HTML、bundle 与 state 各仅可消费一次
        let html_payload = hub.take_standalone_html(&ticket).unwrap();
        assert_eq!(html_payload.preview_id, "p-9");
        assert!(hub.take_standalone_html(&ticket).is_none());

        let js = hub.take_standalone_bundle(&ticket).unwrap();
        assert!(js.contains("export default"));
        assert!(hub.take_standalone_bundle(&ticket).is_none());

        assert!(hub.receive_standalone_state(&ticket, "mounted".into(), None));
        assert!(!hub.receive_standalone_state(&ticket, "mounted".into(), None));
        assert_eq!(handle.receipt_rx.try_recv().unwrap().state, "mounted");
        assert!(hub.standalone_cmd_rx(&ticket).is_some());

        // 撤销会立即使未消费 ticket 失效
        let payload2 = PreviewHub::build_standalone_payload(
            "p-10".into(),
            "session-stats".into(),
            "r-10".into(),
            1,
            json!({}),
            "console.log(1);".into(),
            "empty-sessions",
            "theme-light",
        )
        .unwrap();
        let t2 = hub.issue_standalone_ticket(payload2).unwrap().ticket;
        hub.revoke_standalone_ticket(&t2);
        assert!(hub.take_standalone_html(&t2).is_none());
        assert!(hub.standalone_cmd_rx(&t2).is_none());

        // 独立预览 Fetch 白名单只放行当前端口的 /__dev/preview.* 与 /nsh/
        let policy = PreviewHub::standalone_fetch_policy(8765);
        assert!(policy.is_allowed("http://127.0.0.1:8765/__dev/preview.html?ticket=abc"));
        assert!(policy.is_allowed("http://127.0.0.1:8765/__dev/preview.bundle.js?ticket=abc"));
        assert!(policy.is_allowed("http://127.0.0.1:8765/__dev/preview.state?ticket=abc"));
        assert!(policy.is_allowed("http://127.0.0.1:8765/__dev/preview.cmd?ticket=abc"));
        assert!(policy.is_allowed("http://127.0.0.1:8765/nsh/nsh.wasm"));
        assert!(!policy.is_allowed("http://127.0.0.1:8765/api/state"));
        assert!(!policy.is_allowed("http://127.0.0.1:8765/ws"));
        assert!(!policy.is_allowed("http://127.0.0.1:8765/index.html"));
        assert!(!policy.is_allowed("https://example.com/script.js"));
    }

    #[test]
    fn reusable_interactive_ticket_allows_refresh_until_revoked() {
        let hub = PreviewHub::default();
        let payload = PreviewHub::build_standalone_payload(
            "p-wt-1".into(),
            "tasks".into(),
            "wt-123456".into(),
            1,
            json!({"host": ["v1.theme.get"]}),
            "export default function() {}".into(),
            "two-sessions",
            "theme-dark",
        )
        .unwrap();
        let handle = hub
            .issue_standalone_ticket_with_options(payload, true)
            .unwrap();
        let ticket = handle.ticket;
        // 审阅模式支持浏览器刷新多次读取 HTML 与 bundle
        assert!(hub.take_standalone_html(&ticket).is_some());
        assert!(hub.take_standalone_html(&ticket).is_some());
        assert!(hub.take_standalone_bundle(&ticket).is_some());
        assert!(hub.take_standalone_bundle(&ticket).is_some());
        hub.revoke_standalone_ticket(&ticket);
        assert!(hub.take_standalone_html(&ticket).is_none());
        assert!(hub.take_standalone_bundle(&ticket).is_none());
    }

    #[test]
    fn resolve_worktree_mod_dir_rejects_traversal_and_accepts_shipped_mods() {
        let repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        assert!(resolve_worktree_mod_dir(&repo_root, "tasks").is_some());
        assert!(resolve_worktree_mod_dir(&repo_root, "frame/devtools").is_some());
        assert!(resolve_worktree_mod_dir(&repo_root, "../Cargo.toml").is_none());
        assert!(resolve_worktree_mod_dir(&repo_root, "frame/../mods/tasks").is_none());
        assert!(resolve_worktree_mod_dir(&repo_root, "nonexistent-mod").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dev_defaults_inspect_grant_can_status_and_close_worktree_previews_beyond_cap() {
        use crate::{
            activation::ActivationHub,
            headless::cdp,
            runtime_hooks::{DevContext, WebRuntimeHook},
            service::{Grant, Service},
            telemetry, verify,
        };
        use ewe_core::{agent::AgentManager, host::HostRegistry, snapshot::LiveSnapshotStore};
        use ewe_shell::{devtools::Observations, engine::ShellEngine};
        use std::net::SocketAddr;
        use std::path::PathBuf;

        struct ReadyWebRuntime;

        impl WebRuntimeHook for ReadyWebRuntime {
            fn runtime_search_dirs(
                &self,
                cache_dir: &std::path::Path,
                public_dir: Option<&std::path::Path>,
            ) -> Vec<PathBuf> {
                let mut dirs = Vec::new();
                if let Some(d) = public_dir {
                    dirs.push(d.join("nsh"));
                }
                dirs.push(cache_dir.join("nsh-web"));
                dirs
            }

            fn browser_js_files(&self) -> &'static [&'static str] {
                &["host.js"]
            }

            fn is_ready(
                &self,
                _cache_dir: &std::path::Path,
                _public_dir: Option<&std::path::Path>,
            ) -> bool {
                true
            }
        }

        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        let defaults_dir = repo_root.join("defaults");
        let root = std::env::temp_dir().join(format!("ewe-wt-close-{}", Ulid::new()));
        let state_dir = root.join("state");
        let data_dir = root.join("data");
        let cache_dir = root.join("cache");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();

        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(
                &defaults_dir,
                &state_dir,
                &defaults_dir.join("frame"),
                snapshots,
            )
            .unwrap(),
        ));
        let registry = Arc::new(HostRegistry::new());
        let (state_tx, _) = tokio::sync::broadcast::channel(8);
        let obs = Arc::new(Mutex::new(Observations::new(
            Ulid::new().to_string(),
            registry.method_names(),
        )));
        obs.lock().unwrap().connect_with_platform("web-1", "web");

        let id = obs.lock().unwrap().instance_id().to_owned();
        let svc = Arc::new(Service {
            id,
            host_platform: "web",
            ctx: DevContext {
                shell,
                agents: Arc::new(Mutex::new(AgentManager::new())),
                registry,
                dev_defaults: true,
                config_dir: defaults_dir.clone(),
                data_dir,
                state_dir,
                cache_dir,
                user_mods_dir: defaults_dir.join("mods"),
                user_frame_dir: defaults_dir.join("frame"),
                state_tx,
            },
            public: Mutex::new(None),
            obs,
            previews: Arc::new(PreviewHub::default()),
            cdp: Arc::new(cdp::CdpManager::new(None, cdp::CdpTimeouts::default())),
            verifies: verify::VerifyStore::default(),
            activations: ActivationHub::default(),
            web_mods: Mutex::new(None),
            web_runtime: Mutex::new(Some(Arc::new(ReadyWebRuntime))),
            web_addr: Mutex::new(Some(SocketAddr::from(([127, 0, 0, 1], 18080)))),
            preview_worker: Mutex::new(None),
            desktop_mods: Mutex::new(None),
            control: Mutex::default(),
            telemetry: Arc::new(telemetry::TelemetryStore::ephemeral()),
        });

        // `--dev-defaults` 模式下的典型 inspect-only 授权：grant.preview == false，workspace == None，block == "conversation"
        svc.control.lock().unwrap().grants.insert(
            "web-1".into(),
            Grant {
                token: "tok-inspect".into(),
                block: "conversation".into(),
                preview: false,
                capture: false,
                workspace: None,
                expires: Instant::now() + Duration::from_secs(600),
            },
        );

        // 1. 连续打开、查询并关闭 10 次 worktree 预览（超过 MAX_PREVIEWS_PER_GRANT = 8），绝不再锁死报 busy
        let svc_run = Arc::clone(&svc);
        let repo_str = repo_root.to_string_lossy().into_owned();
        tokio::task::spawn_blocking(move || {
            for i in 0..(MAX_PREVIEWS_PER_GRANT + 2) {
                let opened = svc_run
                    .preview(
                        "web-1",
                        Some("tok-inspect"),
                        "dev.preview.worktree",
                        &json!({
                            "viewId": "web-1",
                            "worktreePath": repo_str,
                            "modKey": "toolbox",
                            "operationId": format!("op-open-{i}"),
                        }),
                    )
                    .unwrap_or_else(|e| panic!("worktree preview #{i} should open, got {e}"));
                let pid = opened["previewId"].as_str().unwrap().to_owned();

                let status = svc_run
                    .preview(
                        "web-1",
                        Some("tok-inspect"),
                        "dev.preview.status",
                        &json!({
                            "viewId": "web-1",
                            "previewId": pid,
                        }),
                    )
                    .expect("inspect grant in --dev-defaults must allow dev.preview.status for worktree preview");
                assert_eq!(status["state"], "ready");

                let closed = svc_run
                    .preview(
                        "web-1",
                        Some("tok-inspect"),
                        "dev.preview.close",
                        &json!({
                            "viewId": "web-1",
                            "previewId": pid,
                            "operationId": format!("op-close-{i}"),
                        }),
                    )
                    .expect("inspect grant in --dev-defaults must allow dev.preview.close for worktree preview");
                assert_eq!(closed["state"], "closed");
            }

            // 2. inspect-only 授权仍拒绝打开草稿预览或操作非 worktree 预览
            let draft_open_err = svc_run
                .preview(
                    "web-1",
                    Some("tok-inspect"),
                    "dev.preview.open",
                    &json!({
                        "viewId": "web-1",
                        "draftId": "d1",
                        "revision": "r1",
                        "operationId": "op-draft",
                    }),
                )
                .unwrap_err();
            assert_eq!(draft_open_err, "denied");

            svc_run.previews.previews.lock().unwrap().insert(
                "p-draft-1".into(),
                PreviewState {
                    preview_id: "p-draft-1".into(),
                    view_id: "web-1".into(),
                    draft_id: "d1".into(),
                    mod_key: "session-stats".into(),
                    revision: "r1".into(),
                    load_id: 1,
                    state: "ready".into(),
                    visible: true,
                    width: 320.0,
                    height: 600.0,
                    fixture: "two-sessions".into(),
                    fixture_seq: 1,
                    theme_mode: "theme-dark".into(),
                    headless: false,
                    preview_url: None,
                    interactive_ticket: None,
                    worktree_path: None,
                    error: None,
                    closed: false,
                },
            );
            assert_eq!(
                svc_run
                    .preview(
                        "web-1",
                        Some("tok-inspect"),
                        "dev.preview.close",
                        &json!({
                            "viewId": "web-1",
                            "previewId": "p-draft-1",
                            "operationId": "op-close-draft",
                        }),
                    )
                    .unwrap_err(),
                "denied"
            );
        })
        .await
        .unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }
}
