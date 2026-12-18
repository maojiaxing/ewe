//! M3：受控隔离预览与固定夹具（仅在宿主已配对 `preview` 范围的目标 Web 页面定向执行）。
//!
//! 安全边界（见 docs/designs/devtools_design.md §7）：
//! - 不使用全局 `state_tx` 广播，通过按 `viewId` 绑定的有界定向通道发送到目标页面；
//! - 预览帧使用独立 `sandbox="allow-scripts"` iframe，不加入生产 `iframePool` / `modBundleCache` / WS 生产 RPC；
//! - 仅支持白名单固定夹具名，所有宿主调用仅由模拟状态响应，拒绝任何未知方法或生产回退。

use super::{RpcResult, Service, drafts};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use ulid::Ulid;

pub(super) const METHODS: &[&str] = &[
    "dev.preview.open",
    "dev.preview.status",
    "dev.preview.close",
    "dev.fixture.apply",
];

const MAX_PREVIEWS_PER_GRANT: usize = 8;
const VIEW_CHANNEL_CAP: usize = 32;

/// 宿主定向发往单个 Web 页面的预览控制通道集合（按 `viewId` 注册与清理）。
#[derive(Default)]
pub(crate) struct PreviewHub {
    views: Mutex<HashMap<String, mpsc::Sender<String>>>,
    previews: Mutex<HashMap<String, PreviewState>>,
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
            "state": self.state,
            "visible": self.visible,
            "width": self.width,
            "height": self.height,
            "fixture": self.fixture,
            "fixtureSeq": self.fixture_seq,
            "theme": self.theme_mode,
            "error": self.error,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreviewReceipt {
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

impl PreviewHub {
    pub(crate) fn register_view(&self, view_id: &str) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel(VIEW_CHANNEL_CAP);
        self.views.lock().unwrap().insert(view_id.to_owned(), tx);
        rx
    }

    pub(crate) fn disconnect_view(&self, view_id: &str) {
        self.views.lock().unwrap().remove(view_id);
        let mut previews = self.previews.lock().unwrap();
        for p in previews.values_mut() {
            if p.view_id == view_id {
                p.closed = true;
                p.state = "disconnected".into();
                p.visible = false;
            }
        }
    }

    pub(crate) fn send_to_view(&self, view_id: &str, payload: &Value) -> bool {
        let tx = self.views.lock().unwrap().get(view_id).cloned();
        let Some(tx) = tx else {
            return false;
        };
        tx.try_send(payload.to_string()).is_ok()
    }

    pub(crate) fn receive_receipt(&self, view_id: &str, receipt: PreviewReceipt) -> bool {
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
        if entry.state == "closed" {
            entry.closed = true;
            entry.visible = false;
        }
        true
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
            closed
        };
        for preview_id in ids {
            let _ = self.send_to_view(
                view_id,
                &json!({"type":"ewe:dev:preview:close","previewId":preview_id}),
            );
        }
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
            closed
        };
        for preview_id in ids {
            let _ = self.send_to_view(
                view_id,
                &json!({"type":"ewe:dev:preview:close","previewId":preview_id}),
            );
        }
    }

    pub(crate) fn close_all(&self) {
        let pairs: Vec<(String, String)> = {
            let mut previews = self.previews.lock().unwrap();
            let mut closed = Vec::new();
            for p in previews.values_mut() {
                if !p.closed {
                    p.closed = true;
                    p.state = "closed".into();
                    p.visible = false;
                    closed.push((p.view_id.clone(), p.preview_id.clone()));
                }
            }
            closed
        };
        for (view_id, preview_id) in pairs {
            let _ = self.send_to_view(
                &view_id,
                &json!({"type":"ewe:dev:preview:close","previewId":preview_id}),
            );
        }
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
        let workspace: Arc<Mutex<drafts::Workspace>> = {
            let ctl = self.control.lock().unwrap();
            let grant = ctl.grant(view, token, std::time::Instant::now())?;
            if !grant.preview || grant.block != drafts::SLOT {
                return Err("denied");
            }
            grant.workspace.clone().ok_or("denied")?
        };
        if !self.obs.lock().unwrap().connected(view) {
            return Err("target_unavailable");
        }

        let op_id = if method == "dev.preview.status" {
            None
        } else {
            let id = p["operationId"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .ok_or("invalid_params")?;
            let sig = drafts::operation_signature(method, p)?;
            if let Some(prior) = drafts::begin_operation(&workspace, id, sig)? {
                return prior;
            }
            Some(id)
        };

        let result = match method {
            "dev.preview.open" => self.preview_open(&workspace, view, p),
            "dev.preview.status" => self.preview_status(view, p),
            "dev.preview.close" => self.preview_close(view, p),
            "dev.fixture.apply" => self.fixture_apply(view, p),
            _ => Err("unsupported"),
        };

        if let Some(id) = op_id {
            drafts::finish_operation(&workspace, id, &result);
        }
        result
    }

    fn preview_open(
        &self,
        workspace: &Mutex<drafts::Workspace>,
        view: &str,
        p: &Value,
    ) -> RpcResult {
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

        let entry = PreviewState {
            preview_id: preview_id.clone(),
            view_id: view.to_owned(),
            draft_id: draft_id.to_owned(),
            mod_key: candidate.mod_key.clone(),
            revision: revision.to_owned(),
            load_id,
            state: "loading".into(),
            visible: false,
            width: 0.0,
            height: 0.0,
            fixture: "two-sessions".into(),
            fixture_seq: 1,
            theme_mode: "theme-dark".into(),
            error: None,
            closed: false,
        };
        let snap = entry.snapshot();
        self.previews
            .previews
            .lock()
            .unwrap()
            .insert(preview_id.clone(), entry);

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
        let (revision, snap) = {
            let mut previews = self.previews.previews.lock().unwrap();
            let entry = previews
                .get_mut(preview_id)
                .filter(|e| e.view_id == view)
                .ok_or("target_unavailable")?;
            entry.closed = true;
            entry.state = "closed".into();
            entry.visible = false;
            (entry.revision.clone(), entry.snapshot())
        };
        let _ = self.previews.send_to_view(
            view,
            &json!({"type":"ewe:dev:preview:close","previewId":preview_id}),
        );
        self.obs.lock().unwrap().draft_event(
            view,
            drafts::SLOT,
            drafts::SLOT,
            "preview.closed",
            Some(&revision),
        );
        Ok(snap)
    }

    fn fixture_apply(&self, view: &str, p: &Value) -> RpcResult {
        let preview_id = p["previewId"].as_str().ok_or("invalid_params")?;
        let name = p["name"].as_str().ok_or("invalid_params")?;
        let Some((kind, payload)) = fixture_payload(name) else {
            return Err("invalid_params");
        };
        let (seq, revision, load_id) = {
            let mut previews = self.previews.previews.lock().unwrap();
            let entry = previews
                .get_mut(preview_id)
                .filter(|e| e.view_id == view && !e.closed)
                .ok_or("target_unavailable")?;
            entry.fixture_seq += 1;
            if kind == "agent" {
                entry.fixture = name.to_owned();
            } else {
                entry.theme_mode = name.to_owned();
            }
            (entry.fixture_seq, entry.revision.clone(), entry.load_id)
        };
        let msg = json!({
            "type": "ewe:dev:preview:fixture",
            "previewId": preview_id,
            "loadId": load_id,
            "fixtureSeq": seq,
            "name": name,
            "kind": kind,
            "payload": payload,
        });
        if !self.previews.send_to_view(view, &msg) {
            return Err("target_unavailable");
        }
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
}
