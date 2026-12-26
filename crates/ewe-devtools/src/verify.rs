//! M4：预览 UI 查询、受限交互、裁剪截图（能力探测）与固定验收场景 `session-count-reactivity`。
//!
//! 证据边界（见 docs/designs/devtools_design.md §8）：
//! - DOM 查询在预览帧内执行，必须与宿主外壳实测的 `preview.visible`、当前 `loadId` 及候选新鲜度共同判定；
//! - `evidenceSource` 明确标为 `frame_dom`，不伪造外部浏览器驱动证据，不作为安全授权依据；
//! - 任何重挂（`loadId` 变化）、预览关闭、运行异常、节点缺失、重复 `testID`、不可见或候选过期都不能判通过。

use crate::{
    drafts,
    headless::{artifacts, cdp},
    preview::PreviewInfo,
    service::{RpcResult, Service},
};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ulid::Ulid;

pub(super) const METHODS: &[&str] = &[
    "dev.ui.tree",
    "dev.ui.query",
    "dev.ui.interact",
    "dev.ui.capture",
    "dev.artifact.read",
    "dev.verify.run",
    "dev.verify.status",
];

const MAX_VERIFY_RUNS: usize = 64;
const MOUNT_TIMEOUT: Duration = Duration::from_secs(10);
const STEP_TIMEOUT: Duration = Duration::from_secs(3);
const RUN_TIMEOUT: Duration = Duration::from_secs(30);
const UI_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Default)]
pub(crate) struct VerifyStore {
    runs: Mutex<HashMap<String, VerifyRun>>,
    order: Mutex<VecDeque<String>>,
}

#[derive(Clone)]
struct VerifyRun {
    view_id: String,
    report: Value,
}

impl VerifyStore {
    fn upsert(&self, run_id: &str, view_id: &str, report: Value) {
        let mut runs = self.runs.lock().unwrap();
        let mut order = self.order.lock().unwrap();
        if !runs.contains_key(run_id) {
            order.push_back(run_id.to_owned());
            while order.len() > MAX_VERIFY_RUNS {
                if let Some(evicted) = order.pop_front() {
                    runs.remove(&evicted);
                }
            }
        }
        runs.insert(
            run_id.to_owned(),
            VerifyRun {
                view_id: view_id.to_owned(),
                report,
            },
        );
    }

    fn get(&self, view_id: &str, run_id: &str) -> Option<Value> {
        self.runs
            .lock()
            .unwrap()
            .get(run_id)
            .filter(|r| r.view_id == view_id)
            .map(|r| r.report.clone())
    }

    pub(super) fn latest_passed_for(
        &self,
        view_id: &str,
        draft_id: &str,
        revision: &str,
    ) -> Option<Value> {
        let runs = self.runs.lock().unwrap();
        let order = self.order.lock().unwrap();
        for run_id in order.iter().rev() {
            if let Some(entry) = runs.get(run_id)
                && entry.view_id == view_id
                && entry.report["draftId"].as_str() == Some(draft_id)
                && entry.report["revision"].as_str() == Some(revision)
                && entry.report["status"].as_str() == Some("passed")
            {
                return Some(entry.report.clone());
            }
        }
        None
    }

    pub(super) fn panel_summaries(&self) -> Vec<Value> {
        let runs = self.runs.lock().unwrap();
        let order = self.order.lock().unwrap();
        order
            .iter()
            .rev()
            .filter_map(|run_id| runs.get(run_id).map(|entry| entry.report.clone()))
            .collect()
    }
}

pub(super) fn validate_test_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}

fn require_preview_grant(
    svc: &Service,
    view: &str,
    token: Option<&str>,
) -> Result<(Arc<Mutex<drafts::Workspace>>, bool), &'static str> {
    let ctl = svc.control.lock().unwrap();
    let grant = ctl.grant(view, token, Instant::now())?;
    if !grant.preview || !drafts::is_draft_slot(&grant.block) {
        return Err("denied");
    }
    let workspace = grant.workspace.clone().ok_or("denied")?;
    Ok((workspace, grant.capture))
}

fn preview_clip(
    width: f64,
    height: f64,
) -> Result<(cdp::Viewport, cdp::ScreenshotClip), &'static str> {
    if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 {
        return Err("target_unavailable");
    }
    let w = width.round();
    let h = height.round();
    let clip = cdp::ScreenshotClip {
        x: 0.0,
        y: 0.0,
        width: w,
        height: h,
        scale: 1.0,
    }
    .validate()
    .map_err(|e| e.kind())?;
    let viewport = cdp::Viewport {
        width: w as u32,
        height: h as u32,
        device_scale_factor: 1.0,
    }
    .validate()
    .map_err(|e| e.kind())?;
    Ok((viewport, clip))
}

fn serialize_browser_diagnostics(diags: &[cdp::BrowserDiagnostic]) -> Vec<Value> {
    diags
        .iter()
        .take(20)
        .map(|d| {
            json!({
                "source": d.source,
                "level": d.level,
                "message": d.message,
                "url": d.url,
                "line": d.line,
                "column": d.column,
            })
        })
        .collect()
}

fn active_preview_for_ui(
    svc: &Service,
    workspace: &Mutex<drafts::Workspace>,
    view: &str,
    preview_id: &str,
) -> Result<PreviewInfo, &'static str> {
    let info = svc
        .previews
        .preview_info(view, preview_id)
        .filter(|p| !p.closed)
        .ok_or("target_unavailable")?;
    if !drafts::is_candidate_fresh(svc, workspace, &info.draft_id, &info.revision) {
        return Err("stale");
    }
    Ok(info)
}

fn is_retryable_interact_reason(reason: Option<&str>) -> bool {
    matches!(reason, Some("obscured" | "not_visible" | "not_found"))
}

fn combine_query_result(info: &PreviewInfo, test_id: &str, raw: Value) -> Value {
    let count = raw["matchCount"].as_u64().unwrap_or(0);
    if count == 0 {
        return json!({
            "status": "failed",
            "reason": "not_found",
            "previewId": info.preview_id,
            "revision": info.revision,
            "loadId": info.load_id,
            "testId": test_id,
            "matchCount": 0,
            "previewVisible": info.visible,
            "evidenceSource": "frame_dom",
        });
    }
    if count > 1 {
        return json!({
            "status": "failed",
            "reason": "duplicate_test_id",
            "previewId": info.preview_id,
            "revision": info.revision,
            "loadId": info.load_id,
            "testId": test_id,
            "matchCount": count,
            "previewVisible": info.visible,
            "evidenceSource": "frame_dom",
        });
    }
    let mut node = raw["node"].clone();
    let frame_visible = node["visible"].as_bool().unwrap_or(false);
    let frame_obscured = node["obscured"].as_bool().unwrap_or(false);
    let enabled = node["enabled"].as_bool().unwrap_or(false);
    let combined_visible = info.visible && frame_visible;
    let combined_obscured = frame_obscured || (frame_visible && !info.visible);
    let interactive = combined_visible && enabled && !combined_obscured;
    if let Some(obj) = node.as_object_mut() {
        obj.insert("visible".into(), json!(combined_visible));
        obj.insert("obscured".into(), json!(combined_obscured));
        obj.insert("interactive".into(), json!(interactive));
    }
    json!({
        "status": "ok",
        "previewId": info.preview_id,
        "revision": info.revision,
        "loadId": info.load_id,
        "testId": test_id,
        "matchCount": 1,
        "previewVisible": info.visible,
        "evidenceSource": "frame_dom",
        "node": node,
    })
}

/// 聚合单项验收结果；必测项有任何非 `passed` 时整体不得判定 `passed`。
pub(super) fn aggregate_verify_status(checks: &[Value]) -> &'static str {
    let mut has_timeout = false;
    let mut has_stale = false;
    let mut has_failed = false;
    for check in checks {
        if check["required"] == false {
            continue;
        }
        match check["status"].as_str().unwrap_or("failed") {
            "passed" => {}
            "stale" => has_stale = true,
            "timeout" => has_timeout = true,
            _ => has_failed = true,
        }
    }
    if has_stale {
        "stale"
    } else if has_failed {
        "failed"
    } else if has_timeout {
        "timeout"
    } else {
        "passed"
    }
}

impl Service {
    pub(super) async fn ui_or_verify(
        self: &Arc<Self>,
        view: &str,
        token: Option<&str>,
        method: &str,
        p: &Value,
    ) -> RpcResult {
        if method == "dev.artifact.read" && self.ctx.dev_defaults {
            {
                let ctl = self.control.lock().unwrap();
                let _ = ctl.grant(view, token, Instant::now())?;
            }
            if !self.obs.lock().unwrap().connected(view) {
                return Err("target_unavailable");
            }
            return self.artifact_read(view, p);
        }
        if !self.is_web_view(view)
            && matches!(method, "dev.ui.tree" | "dev.ui.query" | "dev.ui.interact")
        {
            return Err("unsupported");
        }
        let (workspace, capture_allowed) = require_preview_grant(self, view, token)?;
        if matches!(method, "dev.ui.capture" | "dev.artifact.read") && !capture_allowed {
            return Err("denied");
        }
        if !self.obs.lock().unwrap().connected(view) {
            return Err("target_unavailable");
        }

        let needs_op = matches!(method, "dev.ui.interact" | "dev.verify.run");
        let op_guard = if needs_op {
            let id = p["operationId"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .ok_or("invalid_params")?;
            let sig = drafts::operation_signature(method, p)?;
            match drafts::begin_operation_guard(&workspace, id, sig)? {
                drafts::OperationStart::Replay(prior) => return prior,
                drafts::OperationStart::Started(guard) => Some(guard),
            }
        } else {
            None
        };

        let result = match method {
            "dev.ui.tree" => self.ui_tree(&workspace, view, p).await,
            "dev.ui.query" => self.ui_query(&workspace, view, p).await,
            "dev.ui.interact" => self.ui_interact(&workspace, view, p).await,
            "dev.ui.capture" => self.ui_capture(&workspace, view, p).await,
            "dev.artifact.read" => self.artifact_read(view, p),
            "dev.verify.run" => self.verify_run(&workspace, view, token, p).await,
            "dev.verify.status" => self.verify_status(view, p),
            _ => Err("unsupported"),
        };

        if let Some(guard) = op_guard {
            guard.finish(&result);
        }
        result
    }

    async fn ui_tree(
        &self,
        workspace: &Mutex<drafts::Workspace>,
        view: &str,
        p: &Value,
    ) -> RpcResult {
        let obj = p.as_object().ok_or("invalid_params")?;
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "viewId" | "previewId" | "maxDepth" | "maxNodes"))
        {
            return Err("invalid_params");
        }
        let preview_id = p["previewId"].as_str().ok_or("invalid_params")?;
        let max_depth = match p.get("maxDepth") {
            None => 6u64,
            Some(v) => v
                .as_u64()
                .filter(|&n| (1..=12).contains(&n))
                .ok_or("invalid_params")?,
        };
        let max_nodes = match p.get("maxNodes") {
            None => 100u64,
            Some(v) => v
                .as_u64()
                .filter(|&n| (1..=200).contains(&n))
                .ok_or("invalid_params")?,
        };
        let info = active_preview_for_ui(self, workspace, view, preview_id)?;
        if info.state != "mounted" {
            return Err("target_unavailable");
        }
        let raw = self
            .previews
            .request_ui(
                view,
                preview_id,
                info.load_id,
                "tree",
                json!({"maxDepth": max_depth, "maxNodes": max_nodes}),
                UI_RPC_TIMEOUT,
            )
            .await?;
        let after = active_preview_for_ui(self, workspace, view, preview_id)?;
        if after.load_id != info.load_id || after.revision != info.revision {
            return Err("stale");
        }
        Ok(json!({
            "previewId": after.preview_id,
            "revision": after.revision,
            "loadId": after.load_id,
            "previewVisible": after.visible,
            "evidenceSource": "frame_dom",
            "tree": raw["tree"],
            "nodeCount": raw["nodeCount"],
            "truncated": raw["truncated"],
        }))
    }

    async fn ui_query(
        &self,
        workspace: &Mutex<drafts::Workspace>,
        view: &str,
        p: &Value,
    ) -> RpcResult {
        let obj = p.as_object().ok_or("invalid_params")?;
        if obj.len() != 3
            || !p["viewId"].is_string()
            || !p["previewId"].is_string()
            || !p["testId"].is_string()
        {
            return Err("invalid_params");
        }
        let preview_id = p["previewId"].as_str().ok_or("invalid_params")?;
        let test_id = p["testId"].as_str().ok_or("invalid_params")?;
        if !validate_test_id(test_id) {
            return Err("invalid_params");
        }
        let info = active_preview_for_ui(self, workspace, view, preview_id)?;
        if info.state != "mounted" {
            return Err("target_unavailable");
        }
        let raw = self
            .previews
            .request_ui(
                view,
                preview_id,
                info.load_id,
                "query",
                json!({"testId": test_id}),
                UI_RPC_TIMEOUT,
            )
            .await?;
        let after = active_preview_for_ui(self, workspace, view, preview_id)?;
        if after.load_id != info.load_id || after.revision != info.revision {
            return Err("stale");
        }
        Ok(combine_query_result(&after, test_id, raw))
    }

    async fn ui_interact(
        &self,
        workspace: &Mutex<drafts::Workspace>,
        view: &str,
        p: &Value,
    ) -> RpcResult {
        let obj = p.as_object().ok_or("invalid_params")?;
        let allowed = [
            "viewId",
            "operationId",
            "previewId",
            "action",
            "testId",
            "text",
            "deltaY",
            "state",
            "expectedText",
            "timeoutMs",
        ];
        if !obj.keys().all(|k| allowed.contains(&k.as_str())) {
            return Err("invalid_params");
        }
        let preview_id = p["previewId"].as_str().ok_or("invalid_params")?;
        let action = p["action"].as_str().ok_or("invalid_params")?;
        let test_id = p["testId"].as_str().ok_or("invalid_params")?;
        if !validate_test_id(test_id) {
            return Err("invalid_params");
        }
        if !matches!(action, "click" | "input" | "scroll" | "wait") {
            return Err("invalid_params");
        }

        let info = active_preview_for_ui(self, workspace, view, preview_id)?;
        if info.state != "mounted" {
            return Err("target_unavailable");
        }

        if action == "wait" {
            let target_state = p
                .get("state")
                .map_or(Some("visible"), Value::as_str)
                .ok_or("invalid_params")?;
            if !matches!(
                target_state,
                "visible" | "hidden" | "enabled" | "interactive" | "text"
            ) {
                return Err("invalid_params");
            }
            let expected_text = match p.get("expectedText") {
                None => None,
                Some(v) => Some(v.as_str().ok_or("invalid_params")?),
            };
            if target_state == "text" && expected_text.is_none() {
                return Err("invalid_params");
            }
            let wait_ms = match p.get("timeoutMs") {
                None => 3000u64,
                Some(v) => v
                    .as_u64()
                    .filter(|&ms| (100..=10_000).contains(&ms))
                    .ok_or("invalid_params")?,
            };
            let deadline = Instant::now() + Duration::from_millis(wait_ms);
            loop {
                let cur = active_preview_for_ui(self, workspace, view, preview_id)?;
                if cur.load_id != info.load_id || cur.revision != info.revision {
                    return Err("stale");
                }
                if cur.state != "mounted" {
                    return Ok(json!({
                        "status": "failed",
                        "reason": format!("preview_{}", cur.state),
                        "previewId": cur.preview_id,
                        "revision": cur.revision,
                        "loadId": cur.load_id,
                        "action": "wait",
                        "testId": test_id,
                        "evidenceSource": "frame_dom",
                    }));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(json!({
                        "status": "timeout",
                        "previewId": cur.preview_id,
                        "revision": cur.revision,
                        "loadId": cur.load_id,
                        "action": "wait",
                        "testId": test_id,
                        "evidenceSource": "frame_dom",
                    }));
                }
                let raw = match self
                    .previews
                    .request_ui(
                        view,
                        preview_id,
                        info.load_id,
                        "query",
                        json!({"testId": test_id}),
                        remaining.min(UI_RPC_TIMEOUT),
                    )
                    .await
                {
                    Ok(v) => v,
                    Err("timeout") => continue,
                    Err(e) => return Err(e),
                };
                let after = active_preview_for_ui(self, workspace, view, preview_id)?;
                if after.load_id != info.load_id || after.revision != info.revision {
                    return Err("stale");
                }
                let res = combine_query_result(&after, test_id, raw);
                if res["reason"] == "duplicate_test_id" {
                    return Ok(res);
                }
                let matched = match target_state {
                    "visible" => {
                        res["status"] == "ok" && res["node"]["visible"].as_bool() == Some(true)
                    }
                    "hidden" => {
                        res["reason"] == "not_found"
                            || res["node"]["visible"].as_bool() == Some(false)
                    }
                    "enabled" => {
                        res["status"] == "ok"
                            && res["node"]["visible"].as_bool() == Some(true)
                            && res["node"]["enabled"].as_bool() == Some(true)
                    }
                    "interactive" => {
                        res["status"] == "ok"
                            && res["node"]["interactive"].as_bool() == Some(true)
                    }
                    "text" => {
                        res["status"] == "ok"
                            && res["node"]["visible"].as_bool() == Some(true)
                            && res["node"]["text"].as_str() == expected_text
                    }
                    _ => false,
                };
                if matched {
                    return Ok(json!({
                        "status": "ok",
                        "previewId": after.preview_id,
                        "revision": after.revision,
                        "loadId": after.load_id,
                        "action": "wait",
                        "testId": test_id,
                        "evidenceSource": "frame_dom",
                        "node": res["node"],
                    }));
                }
                if Instant::now() >= deadline {
                    return Ok(json!({
                        "status": "timeout",
                        "previewId": after.preview_id,
                        "revision": after.revision,
                        "loadId": after.load_id,
                        "action": "wait",
                        "testId": test_id,
                        "lastObserved": res["node"],
                        "evidenceSource": "frame_dom",
                    }));
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        }

        let mut action_params = json!({"testId": test_id});
        if action == "input" {
            let text = p["text"]
                .as_str()
                .filter(|s| s.len() <= 1024)
                .ok_or("invalid_params")?;
            action_params["text"] = json!(text);
        } else if action == "scroll" {
            let delta_y = match p.get("deltaY") {
                None => 200.0,
                Some(v) => v
                    .as_f64()
                    .filter(|n| n.is_finite() && n.abs() <= 20_000.0)
                    .ok_or("invalid_params")?,
            };
            action_params["deltaY"] = json!(delta_y);
        }
        let interact_wait_ms = match p.get("timeoutMs") {
            None => 2000u64,
            Some(v) => v
                .as_u64()
                .filter(|&ms| (100..=10_000).contains(&ms))
                .ok_or("invalid_params")?,
        };
        let deadline = Instant::now() + Duration::from_millis(interact_wait_ms);
        loop {
            let cur = active_preview_for_ui(self, workspace, view, preview_id)?;
            if cur.load_id != info.load_id || cur.revision != info.revision {
                return Err("stale");
            }
            if cur.state != "mounted" {
                return Err("target_unavailable");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !cur.visible {
                if remaining.is_zero() {
                    return Ok(json!({
                        "status": "failed",
                        "reason": "obscured",
                        "previewId": cur.preview_id,
                        "revision": cur.revision,
                        "loadId": cur.load_id,
                        "action": action,
                        "testId": test_id,
                        "evidenceSource": "frame_dom",
                    }));
                }
                tokio::time::sleep(POLL_INTERVAL).await;
                continue;
            }
            let raw = self
                .previews
                .request_ui(
                    view,
                    preview_id,
                    info.load_id,
                    action,
                    action_params.clone(),
                    remaining.max(POLL_INTERVAL).min(UI_RPC_TIMEOUT),
                )
                .await?;
            let after = active_preview_for_ui(self, workspace, view, preview_id)?;
            if after.load_id != info.load_id || after.revision != info.revision {
                return Err("stale");
            }
            if raw["status"] == "ok" {
                return Ok(json!({
                    "status": "ok",
                    "reason": Value::Null,
                    "previewId": after.preview_id,
                    "revision": after.revision,
                    "loadId": after.load_id,
                    "action": action,
                    "testId": test_id,
                    "evidenceSource": "frame_dom",
                }));
            }
            let reason = raw.get("reason").and_then(Value::as_str);
            if !is_retryable_interact_reason(reason) || Instant::now() >= deadline {
                return Ok(json!({
                    "status": "failed",
                    "reason": raw.get("reason").cloned().unwrap_or(Value::Null),
                    "previewId": after.preview_id,
                    "revision": after.revision,
                    "loadId": after.load_id,
                    "action": action,
                    "testId": test_id,
                    "evidenceSource": "frame_dom",
                }));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn ui_capture(
        &self,
        workspace: &Mutex<drafts::Workspace>,
        view: &str,
        p: &Value,
    ) -> RpcResult {
        let obj = p.as_object().ok_or("invalid_params")?;
        if obj.len() != 2 || !p["viewId"].is_string() || !p["previewId"].is_string() {
            return Err("invalid_params");
        }
        let preview_id = p["previewId"].as_str().ok_or("invalid_params")?;
        let info = active_preview_for_ui(self, workspace, view, preview_id)?;
        if !info.headless && (info.state != "mounted" || !info.visible) {
            return Err("target_unavailable");
        }
        let (viewport, clip) = preview_clip(info.width, info.height)?;
        if self.cdp.browser_path().is_none() {
            return Err("unsupported");
        }
        {
            let candidate =
                drafts::load_checked_candidate(self, workspace, &info.draft_id, &info.revision)?;
            let mut payload = super::preview::PreviewHub::build_standalone_payload(
                info.preview_id.clone(),
                candidate.mod_key,
                info.revision.clone(),
                info.load_id,
                candidate.declared_caps,
                candidate.js_code,
                &info.fixture,
                &info.theme_mode,
            )?;
            payload.harness_code = candidate.harness_code;
            let session = self.open_headless_preview(payload, viewport).await?;
            let shot_res = session.page().capture_screenshot(clip).await;
            session.close().await;
            let shot = shot_res.map_err(|e| e.kind())?;

            let after = active_preview_for_ui(self, workspace, view, preview_id)?;
            if after.load_id != info.load_id || after.revision != info.revision {
                return Err("stale");
            }
            let summary =
                self.previews
                    .artifacts
                    .store(&self.ctx.cache_dir, view, &after, None, shot)?;
            self.obs.lock().unwrap().draft_event(
                view,
                drafts::SLOT,
                drafts::SLOT,
                "ui.captured",
                Some(&after.revision),
            );
            Ok(summary)
        }
    }

    fn artifact_read(&self, view: &str, p: &Value) -> RpcResult {
        let obj = p.as_object().ok_or("invalid_params")?;
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "viewId" | "artifactId" | "offset" | "limit"))
        {
            return Err("invalid_params");
        }
        let artifact_id = p["artifactId"].as_str().ok_or("invalid_params")?;
        let offset = match p.get("offset") {
            None => 0,
            Some(v) => v.as_u64().ok_or("invalid_params")?,
        };
        let limit = match p.get("limit") {
            None => artifacts::MAX_READ_CHUNK as u64,
            Some(v) => v.as_u64().ok_or("invalid_params")?,
        };
        self.previews
            .artifacts
            .read_chunk(view, artifact_id, offset, limit)
    }

    fn verify_status(&self, view: &str, p: &Value) -> RpcResult {
        let obj = p.as_object().ok_or("invalid_params")?;
        if obj.len() != 2 || !p["viewId"].is_string() || !p["runId"].is_string() {
            return Err("invalid_params");
        }
        let run_id = p["runId"].as_str().ok_or("invalid_params")?;
        self.verifies.get(view, run_id).ok_or("target_unavailable")
    }

    async fn verify_run(
        &self,
        workspace: &Mutex<drafts::Workspace>,
        view: &str,
        token: Option<&str>,
        p: &Value,
    ) -> RpcResult {
        let obj = p.as_object().ok_or("invalid_params")?;
        if obj.len() != 3
            || !p["viewId"].is_string()
            || !p["operationId"].is_string()
            || !p["previewId"].is_string()
        {
            return Err("invalid_params");
        }
        let preview_id = p["previewId"].as_str().ok_or("invalid_params")?;
        let initial_info = active_preview_for_ui(self, workspace, view, preview_id)?;
        let run_id = format!("v-{}", Ulid::new());
        let expected_load_id = initial_info.load_id;
        let expected_revision = initial_info.revision.clone();
        let draft_id = initial_info.draft_id.clone();

        let make_frame_report = |status: &str, checks: &[Value], degraded_reason: &str| {
            json!({
                "runId": run_id,
                "scenario": ewe_shell::draft::SCENARIO,
                "previewId": preview_id,
                "draftId": draft_id,
                "revision": expected_revision,
                "loadId": expected_load_id,
                "platform": "web",
                "evidenceSource": "frame_dom",
                "degradedReason": degraded_reason,
                "unverified": [
                    "theme_readability",
                    "external_browser_screenshot",
                    "independent_browser_dom",
                ],
                "status": status,
                "checks": checks,
            })
        };

        let check_still_valid = || -> Result<PreviewInfo, &'static str> {
            if self
                .control
                .lock()
                .unwrap()
                .grant(view, token, Instant::now())
                .is_err()
            {
                return Err("denied");
            }
            if !self.obs.lock().unwrap().connected(view) {
                return Err("target_unavailable");
            }
            let Some(cur) = self.previews.preview_info(view, preview_id) else {
                return Err("stale");
            };
            if cur.closed || cur.load_id != expected_load_id || cur.revision != expected_revision {
                return Err("stale");
            }
            if !drafts::is_candidate_fresh(self, workspace, &draft_id, &expected_revision) {
                return Err("stale");
            }
            Ok(cur)
        };

        // 优先走独立无头 CDP 浏览器验证（evidenceSource = "browser"）；无可用浏览器时明确降级为 frame_dom。
        if self.cdp.browser_path().is_some() && self.has_web_preview() {
            let (viewport, clip) = if initial_info.visible
                && initial_info.width >= 1.0
                && initial_info.height >= 1.0
            {
                preview_clip(initial_info.width, initial_info.height)?
            } else {
                preview_clip(360.0, 640.0)?
            };
            let candidate =
                drafts::load_checked_candidate(self, workspace, &draft_id, &expected_revision)?;
            let mut payload = super::preview::PreviewHub::build_standalone_payload(
                preview_id.to_owned(),
                candidate.mod_key,
                expected_revision.clone(),
                expected_load_id,
                candidate.declared_caps,
                candidate.js_code,
                "two-sessions",
                "theme-dark",
            )?;
            payload.harness_code = candidate.harness_code;

            match self.open_headless_preview_session(payload, viewport).await {
                Ok(session) => {
                    return self
                        .verify_run_browser(
                            session,
                            clip,
                            &run_id,
                            view,
                            preview_id,
                            &draft_id,
                            &expected_revision,
                            expected_load_id,
                            &check_still_valid,
                        )
                        .await;
                }
                Err(super::preview::HeadlessOpenError::Unsupported) => {}
                Err(super::preview::HeadlessOpenError::RuntimeNotReady) => {
                    return Err("runtime_not_ready");
                }
                Err(super::preview::HeadlessOpenError::MountFailed {
                    state,
                    error,
                    diagnostics,
                }) => {
                    let diag_json = serialize_browser_diagnostics(&diagnostics);
                    let checks = vec![json!({
                        "name": "mount",
                        "status": "failed",
                        "reason": state,
                        "error": error,
                        "source": "host_receipt",
                        "required": true,
                    })];
                    let report = json!({
                        "runId": run_id,
                        "scenario": ewe_shell::draft::SCENARIO,
                        "previewId": preview_id,
                        "draftId": draft_id,
                        "revision": expected_revision,
                        "loadId": expected_load_id,
                        "platform": "web",
                        "evidenceSource": "browser",
                        "browserDiagnostics": diag_json,
                        "unverified": ["theme_readability", "external_browser_screenshot"],
                        "status": "failed",
                        "checks": checks,
                    });
                    self.verifies.upsert(&run_id, view, report.clone());
                    return Ok(report);
                }
                Err(super::preview::HeadlessOpenError::MountTimeout { diagnostics }) => {
                    let diag_json = serialize_browser_diagnostics(&diagnostics);
                    let checks = vec![json!({
                        "name": "mount",
                        "status": "timeout",
                        "reason": "mount_timeout",
                        "source": "host_receipt",
                        "required": true,
                    })];
                    let report = json!({
                        "runId": run_id,
                        "scenario": ewe_shell::draft::SCENARIO,
                        "previewId": preview_id,
                        "draftId": draft_id,
                        "revision": expected_revision,
                        "loadId": expected_load_id,
                        "platform": "web",
                        "evidenceSource": "browser",
                        "browserDiagnostics": diag_json,
                        "unverified": ["theme_readability", "external_browser_screenshot"],
                        "status": "timeout",
                        "checks": checks,
                    });
                    self.verifies.upsert(&run_id, view, report.clone());
                    return Ok(report);
                }
                Err(super::preview::HeadlessOpenError::Rpc(kind)) => return Err(kind),
            }
        }

        // 无头桌面预览没有宿主 Web 标签页，无法降级为 frame_dom，必须明确返回 unsupported。
        if initial_info.headless {
            return Err("unsupported");
        }

        let degraded_reason = "browser_unavailable";
        let mut checks: Vec<Value> = Vec::new();
        self.verifies.upsert(
            &run_id,
            view,
            make_frame_report("running", &checks, degraded_reason),
        );

        let run_deadline = Instant::now() + RUN_TIMEOUT;

        // 步骤 1：确认挂载且外壳槽位可见（最多 10s）
        let mount_deadline = (Instant::now() + MOUNT_TIMEOUT).min(run_deadline);
        let mount_check = loop {
            match check_still_valid() {
                Err("denied") => return Err("denied"),
                Err("target_unavailable") => return Err("target_unavailable"),
                Err(_) => {
                    break json!({"name":"mount","status":"stale","source":"host_receipt","required":true});
                }
                Ok(cur) => {
                    if cur.state == "mounted" && cur.visible {
                        break json!({"name":"mount","status":"passed","source":"host_receipt","required":true});
                    }
                    if matches!(
                        cur.state.as_str(),
                        "error" | "runtime_error" | "closed" | "disconnected"
                    ) {
                        break json!({"name":"mount","status":"failed","reason":cur.state,"source":"host_receipt","required":true});
                    }
                    if Instant::now() >= mount_deadline {
                        let reason = if cur.state == "mounted" && !cur.visible {
                            "preview_not_visible"
                        } else {
                            "mount_timeout"
                        };
                        let st = if cur.state == "mounted" && !cur.visible {
                            "failed"
                        } else {
                            "timeout"
                        };
                        break json!({"name":"mount","status":st,"reason":reason,"source":"host_receipt","required":true});
                    }
                }
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        };
        checks.push(mount_check);
        self.verifies.upsert(
            &run_id,
            view,
            make_frame_report("running", &checks, degraded_reason),
        );

        if checks[0]["status"] == "passed" {
            // 步骤 2：初始两个会话（若当前夹具不是 two-sessions 则主动应用）
            let initial_seq = match check_still_valid() {
                Ok(cur) if cur.fixture == "two-sessions" => Ok(cur.fixture_seq),
                Ok(_) => self
                    .previews
                    .apply_fixture(view, preview_id, "two-sessions")
                    .map(|(seq, _, _)| seq),
                Err(e) => Err(e),
            };
            let initial_check = match initial_seq {
                Ok(seq) => {
                    self.await_session_count(
                        "initial",
                        "会话 2",
                        seq,
                        view,
                        preview_id,
                        expected_load_id,
                        (Instant::now() + STEP_TIMEOUT).min(run_deadline),
                        &check_still_valid,
                    )
                    .await
                }
                Err("denied") => return Err("denied"),
                Err(_) => {
                    json!({"name":"initial","status":"stale","source":"frame_dom","required":true})
                }
            };
            checks.push(initial_check);
            self.verifies.upsert(
                &run_id,
                view,
                make_frame_report("running", &checks, degraded_reason),
            );
        }

        if checks.last().is_some_and(|c| c["status"] == "passed") {
            // 步骤 3：同一实例切换三个会话 -> "会话 3"
            let step3 = match self
                .previews
                .apply_fixture(view, preview_id, "three-sessions")
            {
                Ok((seq, _, load)) if load == expected_load_id => {
                    self.obs.lock().unwrap().draft_event(
                        view,
                        drafts::SLOT,
                        drafts::SLOT,
                        "fixture.sent",
                        Some(&expected_revision),
                    );
                    self.await_session_count(
                        "reactive_update",
                        "会话 3",
                        seq,
                        view,
                        preview_id,
                        expected_load_id,
                        (Instant::now() + STEP_TIMEOUT).min(run_deadline),
                        &check_still_valid,
                    )
                    .await
                }
                _ => {
                    json!({"name":"reactive_update","status":"stale","source":"frame_dom","required":true})
                }
            };
            checks.push(step3);
            self.verifies.upsert(
                &run_id,
                view,
                make_frame_report("running", &checks, degraded_reason),
            );
        }

        if checks.last().is_some_and(|c| c["status"] == "passed") {
            // 步骤 4：同一实例清空会话 -> "会话 0"
            let step4 = match self
                .previews
                .apply_fixture(view, preview_id, "empty-sessions")
            {
                Ok((seq, _, load)) if load == expected_load_id => {
                    self.obs.lock().unwrap().draft_event(
                        view,
                        drafts::SLOT,
                        drafts::SLOT,
                        "fixture.sent",
                        Some(&expected_revision),
                    );
                    self.await_session_count(
                        "empty_state",
                        "会话 0",
                        seq,
                        view,
                        preview_id,
                        expected_load_id,
                        (Instant::now() + STEP_TIMEOUT).min(run_deadline),
                        &check_still_valid,
                    )
                    .await
                }
                _ => {
                    json!({"name":"empty_state","status":"stale","source":"frame_dom","required":true})
                }
            };
            checks.push(step4);
            self.verifies.upsert(
                &run_id,
                view,
                make_frame_report("running", &checks, degraded_reason),
            );
        }

        if checks.last().is_some_and(|c| c["status"] == "passed") {
            // 步骤 5：切换亮/暗主题后仍可见且无异常；配色可读性标记需人工确认
            let mut theme_ok = true;
            let mut theme_status = "passed";
            let mut theme_reason: Option<&str> = None;
            for theme_name in ["theme-light", "theme-dark"] {
                let applied = self.previews.apply_fixture(view, preview_id, theme_name);
                let Ok((seq, _, load)) = applied else {
                    theme_ok = false;
                    theme_status = "stale";
                    break;
                };
                if load != expected_load_id {
                    theme_ok = false;
                    theme_status = "stale";
                    break;
                }
                let res = self
                    .await_session_count(
                        "theme_switch",
                        "会话 0",
                        seq,
                        view,
                        preview_id,
                        expected_load_id,
                        (Instant::now() + STEP_TIMEOUT).min(run_deadline),
                        &check_still_valid,
                    )
                    .await;
                if res["status"] != "passed" {
                    theme_ok = false;
                    theme_status = match res["status"].as_str() {
                        Some("stale") => "stale",
                        Some("timeout") => "timeout",
                        _ => "failed",
                    };
                    theme_reason = res["reason"].as_str().map(|r| match r {
                        "not_visible" => "not_visible",
                        "duplicate_test_id" => "duplicate_test_id",
                        "runtime_error" => "runtime_error",
                        _ => "theme_render_failed",
                    });
                    break;
                }
            }
            checks.push(json!({
                "name": "theme_switch",
                "status": theme_status,
                "reason": theme_reason,
                "source": "frame_dom",
                "required": true,
            }));
            if theme_ok {
                checks.push(json!({
                    "name": "theme_readability",
                    "status": "needs_review",
                    "source": "manual",
                    "required": false,
                    "note": "当前无可用无头浏览器，已降级为 frame_dom，配色可读性与独立浏览器证据需人工确认",
                }));
            }
        }

        let final_status = aggregate_verify_status(&checks);
        let report = make_frame_report(final_status, &checks, degraded_reason);
        self.verifies.upsert(&run_id, view, report.clone());
        self.obs.lock().unwrap().draft_event(
            view,
            drafts::SLOT,
            drafts::SLOT,
            "verify.completed",
            Some(&expected_revision),
        );
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn verify_run_browser(
        &self,
        mut session: super::preview::HeadlessPreviewSession,
        clip: cdp::ScreenshotClip,
        run_id: &str,
        view: &str,
        preview_id: &str,
        draft_id: &str,
        expected_revision: &str,
        expected_load_id: u64,
        check_valid: &impl Fn() -> Result<PreviewInfo, &'static str>,
    ) -> RpcResult {
        let run_deadline = Instant::now() + RUN_TIMEOUT;
        let mut checks: Vec<Value> = vec![json!({
            "name": "mount",
            "status": "passed",
            "source": "host_receipt",
            "required": true,
        })];
        let mut theme_artifacts = serde_json::Map::new();

        let make_report = |status: &str,
                           checks: &[Value],
                           diags: &[cdp::BrowserDiagnostic],
                           arts: &serde_json::Map<String, Value>| {
            let mut unverified = vec!["theme_readability"];
            if !arts.contains_key("themeLight") || !arts.contains_key("themeDark") {
                unverified.push("external_browser_screenshot");
            }
            let mut report = json!({
                "runId": run_id,
                "scenario": ewe_shell::draft::SCENARIO,
                "previewId": preview_id,
                "draftId": draft_id,
                "revision": expected_revision,
                "loadId": expected_load_id,
                "platform": "web",
                "evidenceSource": "browser",
                "browserDiagnostics": serialize_browser_diagnostics(diags),
                "unverified": unverified,
                "status": status,
                "checks": checks,
            });
            if !arts.is_empty() {
                report["artifacts"] = Value::Object(arts.clone());
            }
            report
        };

        self.verifies.upsert(
            run_id,
            view,
            make_report("running", &checks, &[], &theme_artifacts),
        );

        // 步骤 2：初始两个会话 -> "会话 2"
        let step2 = self
            .await_browser_session_count(
                session.page(),
                "initial",
                "会话 2",
                1,
                (Instant::now() + STEP_TIMEOUT).min(run_deadline),
                check_valid,
            )
            .await;
        checks.push(step2);
        self.verifies.upsert(
            run_id,
            view,
            make_report(
                "running",
                &checks,
                &session.page().diagnostics(),
                &theme_artifacts,
            ),
        );

        // 步骤 3：同一实例切换三个会话 -> "会话 3"
        if checks.last().is_some_and(|c| c["status"] == "passed") {
            let step3 = match session.apply_fixture("three-sessions").await {
                Ok(seq) => {
                    self.obs.lock().unwrap().draft_event(
                        view,
                        drafts::SLOT,
                        drafts::SLOT,
                        "fixture.sent",
                        Some(expected_revision),
                    );
                    self.await_browser_session_count(
                        session.page(),
                        "reactive_update",
                        "会话 3",
                        seq,
                        (Instant::now() + STEP_TIMEOUT).min(run_deadline),
                        check_valid,
                    )
                    .await
                }
                Err(_) => {
                    json!({"name":"reactive_update","status":"stale","source":"browser","required":true})
                }
            };
            checks.push(step3);
            self.verifies.upsert(
                run_id,
                view,
                make_report(
                    "running",
                    &checks,
                    &session.page().diagnostics(),
                    &theme_artifacts,
                ),
            );
        }

        // 步骤 4：同一实例清空会话 -> "会话 0"
        if checks.last().is_some_and(|c| c["status"] == "passed") {
            let step4 = match session.apply_fixture("empty-sessions").await {
                Ok(seq) => {
                    self.obs.lock().unwrap().draft_event(
                        view,
                        drafts::SLOT,
                        drafts::SLOT,
                        "fixture.sent",
                        Some(expected_revision),
                    );
                    self.await_browser_session_count(
                        session.page(),
                        "empty_state",
                        "会话 0",
                        seq,
                        (Instant::now() + STEP_TIMEOUT).min(run_deadline),
                        check_valid,
                    )
                    .await
                }
                Err(_) => {
                    json!({"name":"empty_state","status":"stale","source":"browser","required":true})
                }
            };
            checks.push(step4);
            self.verifies.upsert(
                run_id,
                view,
                make_report(
                    "running",
                    &checks,
                    &session.page().diagnostics(),
                    &theme_artifacts,
                ),
            );
        }

        // 步骤 5：切换亮/暗主题，验证可见性并采集亮/暗主题裁剪截图 artifactId
        if checks.last().is_some_and(|c| c["status"] == "passed") {
            let mut theme_ok = true;
            let mut theme_status = "passed";
            let mut theme_reason: Option<&str> = None;
            for (theme_name, art_key) in
                [("theme-light", "themeLight"), ("theme-dark", "themeDark")]
            {
                let Ok(seq) = session.apply_fixture(theme_name).await else {
                    theme_ok = false;
                    theme_status = "stale";
                    break;
                };
                let res = self
                    .await_browser_session_count(
                        session.page(),
                        "theme_switch",
                        "会话 0",
                        seq,
                        (Instant::now() + STEP_TIMEOUT).min(run_deadline),
                        check_valid,
                    )
                    .await;
                if res["status"] != "passed" {
                    theme_ok = false;
                    theme_status = match res["status"].as_str() {
                        Some("stale") => "stale",
                        Some("timeout") => "timeout",
                        _ => "failed",
                    };
                    theme_reason = res["reason"].as_str().map(|r| match r {
                        "not_visible" => "not_visible",
                        "duplicate_test_id" => "duplicate_test_id",
                        "runtime_error" => "runtime_error",
                        _ => "theme_render_failed",
                    });
                    break;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
                if let Ok(cur) = check_valid()
                    && let Ok(shot) = session.page().capture_screenshot(clip).await
                    && let Ok(summary) = self.previews.artifacts.store(
                        &self.ctx.cache_dir,
                        view,
                        &cur,
                        Some(run_id.to_owned()),
                        shot,
                    )
                    && let Some(art_id) = summary["artifactId"].as_str()
                {
                    theme_artifacts.insert(art_key.into(), json!(art_id));
                }
            }
            checks.push(json!({
                "name": "theme_switch",
                "status": theme_status,
                "reason": theme_reason,
                "source": "browser",
                "required": true,
            }));
            if theme_ok {
                let mut readability = json!({
                    "name": "theme_readability",
                    "status": "needs_review",
                    "source": "manual",
                    "required": false,
                    "note": "已附亮/暗主题无头浏览器裁剪图，配色可读性仍需用户人工确认",
                });
                if !theme_artifacts.is_empty() {
                    readability["artifacts"] = Value::Object(theme_artifacts.clone());
                }
                checks.push(readability);
            }
        }

        // 汇总浏览器 console/runtime/log/fetch 异常：存在任何 error 级诊断则判定 browser_diagnostics 失败
        let all_diags = session.page().diagnostics();
        session.close().await;

        let error_diags: Vec<Value> = all_diags
            .iter()
            .filter(|d| d.level == "error")
            .take(10)
            .map(|d| {
                json!({
                    "source": d.source,
                    "level": d.level,
                    "message": d.message,
                })
            })
            .collect();
        if error_diags.is_empty() {
            checks.push(json!({
                "name": "browser_diagnostics",
                "status": "passed",
                "source": "browser",
                "required": true,
            }));
        } else {
            checks.push(json!({
                "name": "browser_diagnostics",
                "status": "failed",
                "reason": "browser_error",
                "source": "browser",
                "required": true,
                "errors": error_diags,
            }));
        }

        let final_status = aggregate_verify_status(&checks);
        let report = make_report(final_status, &checks, &all_diags, &theme_artifacts);
        self.verifies.upsert(run_id, view, report.clone());
        self.obs.lock().unwrap().draft_event(
            view,
            drafts::SLOT,
            drafts::SLOT,
            "verify.completed",
            Some(expected_revision),
        );
        Ok(report)
    }

    async fn await_browser_session_count(
        &self,
        page: &cdp::CdpPage,
        name: &str,
        expected: &str,
        fixture_seq: u64,
        deadline: Instant,
        check_valid: &impl Fn() -> Result<PreviewInfo, &'static str>,
    ) -> Value {
        let mut last_observed: Option<String> = None;
        let mut last_reason: Option<String> = None;
        loop {
            if check_valid().is_err() {
                return json!({
                    "name": name,
                    "status": "stale",
                    "fixtureSeq": fixture_seq,
                    "expected": expected,
                    "source": "browser",
                    "required": true,
                });
            }
            if page
                .diagnostics()
                .iter()
                .any(|d| d.level == "error" && matches!(d.source, "runtime" | "console"))
            {
                return json!({
                    "name": name,
                    "status": "failed",
                    "reason": "runtime_error",
                    "fixtureSeq": fixture_seq,
                    "expected": expected,
                    "source": "browser",
                    "required": true,
                });
            }
            if Instant::now() >= deadline {
                break;
            }
            match page.query_test_id("session-count").await {
                Ok(obs) => {
                    if check_valid().is_err() {
                        return json!({
                            "name": name,
                            "status": "stale",
                            "fixtureSeq": fixture_seq,
                            "expected": expected,
                            "source": "browser",
                            "required": true,
                        });
                    }
                    if obs.match_count > 1 {
                        return json!({
                            "name": name,
                            "status": "failed",
                            "reason": "duplicate_test_id",
                            "matchCount": obs.match_count,
                            "fixtureSeq": fixture_seq,
                            "expected": expected,
                            "source": "browser",
                            "required": true,
                        });
                    }
                    if obs.match_count == 1 {
                        let text = obs.text.unwrap_or_default();
                        if obs.visible && text == expected {
                            return json!({
                                "name": name,
                                "status": "passed",
                                "fixtureSeq": fixture_seq,
                                "expected": expected,
                                "observed": text,
                                "source": "browser",
                                "required": true,
                            });
                        }
                        last_observed = Some(text);
                        last_reason = Some(if !obs.visible {
                            "not_visible".into()
                        } else {
                            "text_mismatch".into()
                        });
                    } else {
                        last_reason = Some("not_found".into());
                    }
                }
                Err(cdp::CdpError::Timeout(_)) => {}
                Err(_) => {
                    return json!({
                        "name": name,
                        "status": "failed",
                        "reason": "browser_error",
                        "fixtureSeq": fixture_seq,
                        "expected": expected,
                        "source": "browser",
                        "required": true,
                    });
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        let (status, reason) =
            if last_observed.is_some() || last_reason.as_deref() == Some("not_visible") {
                (
                    "failed",
                    last_reason.unwrap_or_else(|| "text_mismatch".into()),
                )
            } else {
                (
                    "timeout",
                    last_reason.unwrap_or_else(|| "no_observation".into()),
                )
            };
        json!({
            "name": name,
            "status": status,
            "reason": reason,
            "fixtureSeq": fixture_seq,
            "expected": expected,
            "observed": last_observed,
            "source": "browser",
            "required": true,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn await_session_count(
        &self,
        name: &str,
        expected: &str,
        fixture_seq: u64,
        view: &str,
        preview_id: &str,
        expected_load_id: u64,
        deadline: Instant,
        check_valid: &impl Fn() -> Result<PreviewInfo, &'static str>,
    ) -> Value {
        let mut last_observed: Option<String> = None;
        let mut last_reason: Option<String> = None;
        loop {
            let cur = match check_valid() {
                Ok(c) => c,
                Err(_) => {
                    return json!({
                        "name": name,
                        "status": "stale",
                        "fixtureSeq": fixture_seq,
                        "expected": expected,
                        "source": "frame_dom",
                        "required": true,
                    });
                }
            };
            if cur.state == "runtime_error" || cur.state == "error" {
                return json!({
                    "name": name,
                    "status": "failed",
                    "reason": cur.state,
                    "fixtureSeq": fixture_seq,
                    "expected": expected,
                    "source": "frame_dom",
                    "required": true,
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match self
                .previews
                .request_ui(
                    view,
                    preview_id,
                    expected_load_id,
                    "query",
                    json!({"testId": "session-count"}),
                    remaining.min(UI_RPC_TIMEOUT),
                )
                .await
            {
                Ok(raw) => {
                    let after = match check_valid() {
                        Ok(c) => c,
                        Err(_) => {
                            return json!({
                                "name": name,
                                "status": "stale",
                                "fixtureSeq": fixture_seq,
                                "expected": expected,
                                "source": "frame_dom",
                                "required": true,
                            });
                        }
                    };
                    if after.state == "runtime_error" || after.state == "error" {
                        return json!({
                            "name": name,
                            "status": "failed",
                            "reason": after.state,
                            "fixtureSeq": fixture_seq,
                            "expected": expected,
                            "source": "frame_dom",
                            "required": true,
                        });
                    }
                    let res = combine_query_result(&after, "session-count", raw);
                    if res["reason"] == "duplicate_test_id" {
                        return json!({
                            "name": name,
                            "status": "failed",
                            "reason": "duplicate_test_id",
                            "matchCount": res["matchCount"],
                            "fixtureSeq": fixture_seq,
                            "expected": expected,
                            "source": "frame_dom",
                            "required": true,
                        });
                    }
                    if res["status"] == "ok" {
                        let visible = res["node"]["visible"].as_bool().unwrap_or(false);
                        let text = res["node"]["text"].as_str().unwrap_or("").trim().to_owned();
                        if visible && text == expected {
                            return json!({
                                "name": name,
                                "status": "passed",
                                "fixtureSeq": fixture_seq,
                                "expected": expected,
                                "observed": text,
                                "source": "frame_dom",
                                "required": true,
                            });
                        }
                        last_observed = Some(text);
                        last_reason = Some(if !visible {
                            "not_visible".into()
                        } else {
                            "text_mismatch".into()
                        });
                    } else {
                        last_reason = res["reason"].as_str().map(str::to_owned);
                    }
                }
                Err("stale") => {
                    return json!({
                        "name": name,
                        "status": "stale",
                        "fixtureSeq": fixture_seq,
                        "expected": expected,
                        "source": "frame_dom",
                        "required": true,
                    });
                }
                Err("timeout") => {}
                Err(_) => {
                    return json!({
                        "name": name,
                        "status": "stale",
                        "fixtureSeq": fixture_seq,
                        "expected": expected,
                        "source": "frame_dom",
                        "required": true,
                    });
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        // 若稳定读取到了相反的值或不可见节点，按 §8.3 记 failed；完全无观测结果记 timeout。
        let (status, reason) =
            if last_observed.is_some() || last_reason.as_deref() == Some("not_visible") {
                (
                    "failed",
                    last_reason.unwrap_or_else(|| "text_mismatch".into()),
                )
            } else {
                (
                    "timeout",
                    last_reason.unwrap_or_else(|| "no_observation".into()),
                )
            };
        json!({
            "name": name,
            "status": status,
            "reason": reason,
            "fixtureSeq": fixture_seq,
            "expected": expected,
            "observed": last_observed,
            "source": "frame_dom",
            "required": true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_test_id_rejects_css_selectors_and_empty() {
        assert!(validate_test_id("session-count"));
        assert!(validate_test_id("panel.item:1_a"));
        for bad in [
            "",
            "a b",
            "a\"b",
            "[data-testid=x]",
            "a>b",
            "../x",
            &"a".repeat(129),
        ] {
            assert!(!validate_test_id(bad), "should reject {bad:?}");
        }
    }

    #[test]
    fn aggregate_status_respects_required_and_optional_checks() {
        assert_eq!(
            aggregate_verify_status(&[
                json!({"name":"mount","status":"passed","required":true}),
                json!({"name":"theme_readability","status":"needs_review","required":false}),
            ]),
            "passed"
        );
        assert_eq!(
            aggregate_verify_status(&[
                json!({"name":"mount","status":"passed","required":true}),
                json!({"name":"reactive_update","status":"failed","required":true}),
            ]),
            "failed"
        );
        assert_eq!(
            aggregate_verify_status(&[
                json!({"name":"mount","status":"passed","required":true}),
                json!({"name":"initial","status":"timeout","required":true}),
            ]),
            "timeout"
        );
        assert_eq!(
            aggregate_verify_status(&[
                json!({"name":"mount","status":"passed","required":true}),
                json!({"name":"initial","status":"stale","required":true}),
                json!({"name":"reactive_update","status":"failed","required":true}),
            ]),
            "stale"
        );
    }

    #[test]
    fn combine_query_result_requires_host_and_frame_visibility_and_uniqueness() {
        let info = PreviewInfo {
            preview_id: "p-1".into(),
            draft_id: "d-1".into(),
            revision: "r-1".into(),
            load_id: 1,
            state: "mounted".into(),
            visible: false,
            width: 300.0,
            height: 400.0,
            fixture: "two-sessions".into(),
            fixture_seq: 1,
            theme_mode: "theme-dark".into(),
            headless: false,
            closed: false,
        };
        let hidden_host = combine_query_result(
            &info,
            "session-count",
            json!({"matchCount": 1, "node": {"testId":"session-count","text":"会话 2","visible":true,"obscured":false,"enabled":true}}),
        );
        assert_eq!(hidden_host["status"], "ok");
        assert_eq!(hidden_host["node"]["visible"], false);
        assert_eq!(hidden_host["node"]["obscured"], true);
        assert_eq!(hidden_host["node"]["interactive"], false);

        let visible_info = PreviewInfo {
            visible: true,
            ..info.clone()
        };
        let obscured_in_frame = combine_query_result(
            &visible_info,
            "session-count",
            json!({"matchCount": 1, "node": {"testId":"session-count","text":"会话 2","visible":true,"obscured":true,"enabled":true}}),
        );
        assert_eq!(obscured_in_frame["node"]["visible"], true);
        assert_eq!(obscured_in_frame["node"]["obscured"], true);
        assert_eq!(obscured_in_frame["node"]["interactive"], false);

        let interactive_ok = combine_query_result(
            &visible_info,
            "session-count",
            json!({"matchCount": 1, "node": {"testId":"session-count","text":"会话 2","visible":true,"obscured":false,"enabled":true}}),
        );
        assert_eq!(interactive_ok["node"]["interactive"], true);

        assert!(is_retryable_interact_reason(Some("obscured")));
        assert!(is_retryable_interact_reason(Some("not_visible")));
        assert!(is_retryable_interact_reason(Some("not_found")));
        assert!(!is_retryable_interact_reason(Some("disabled")));
        assert!(!is_retryable_interact_reason(Some("duplicate_test_id")));

        let dup = combine_query_result(&info, "session-count", json!({"matchCount": 2}));
        assert_eq!(dup["status"], "failed");
        assert_eq!(dup["reason"], "duplicate_test_id");

        let missing = combine_query_result(&info, "session-count", json!({"matchCount": 0}));
        assert_eq!(missing["status"], "failed");
        assert_eq!(missing["reason"], "not_found");
    }

    #[test]
    fn preview_clip_enforces_visibility_and_pixel_limits() {
        let (vp, clip) = preview_clip(320.4, 639.6).unwrap();
        assert_eq!((vp.width, vp.height), (320, 640));
        assert_eq!((clip.width, clip.height), (320.0, 640.0));
        assert_eq!(preview_clip(0.0, 400.0).unwrap_err(), "target_unavailable");
        assert_eq!(
            preview_clip(f64::NAN, 400.0).unwrap_err(),
            "target_unavailable"
        );
        assert_eq!(preview_clip(5000.0, 200.0).unwrap_err(), "invalid_params");
        assert_eq!(preview_clip(2500.0, 2500.0).unwrap_err(), "invalid_params");
    }
}
