//! 仅限 `--dev-defaults` 模式的主工作台无头 CDP 自检（`dev.workbench.check`）。
//!
//! 安全边界：
//! - 严格限定在 `ctx.dev_defaults == true` 且宿主绑定本机 loopback Web 地址时开放；
//!   生产/用户配置模式一律返回 `denied`，绝不触碰用户正式会话与配置；
//! - 网络层使用 `FetchPolicy::dev_defaults_workbench(port)` 阻断所有外网、跨端口及 `/__dev/*`
//!   （包括 `/__dev/shell/approvals`、`pair`、`activate`、`trust` 与预览端点）；
//! - DOM 查询与枚举交互严格限定在沙箱 `app-frame.html` 子 iframe 内（零任意 JS 执行），
//!   结构上无法查询或点击顶层 `#trusted-approval-bar`；
//! - 截图写入私有 `ArtifactStore`（`0400` 只读），经 `dev.artifact.read` 有界分片读取并在视图关闭/过期时自动清理。

use crate::{
    headless::cdp,
    service::{RpcResult, Service},
    verify::validate_test_id,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const METHODS: &[&str] = &["dev.workbench.check"];

const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 800;
const DEFAULT_WAIT_TEST_ID: &str = "conversation-composer-input";
const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const MAX_STEPS: usize = 16;
const MAX_INPUT_TEXT_LEN: usize = 2048;
const POLL_INTERVAL: Duration = Duration::from_millis(60);

#[derive(Debug, Clone)]
enum WorkbenchStep {
    Click {
        test_id: String,
        timeout_ms: u64,
    },
    Input {
        test_id: String,
        text: String,
        timeout_ms: u64,
    },
    Wait {
        test_id: String,
        state: String,
        expected_text: Option<String>,
        timeout_ms: u64,
    },
    Press {
        key: String,
    },
}

#[derive(Debug, Clone)]
struct WorkbenchCheckParams {
    width: u32,
    height: u32,
    wait_for_test_id: String,
    timeout_ms: u64,
    capture: bool,
    steps: Vec<WorkbenchStep>,
}

fn parse_params(p: &Value) -> Result<WorkbenchCheckParams, &'static str> {
    let obj = p.as_object().ok_or("invalid_params")?;
    let allowed = [
        "viewId",
        "width",
        "height",
        "waitForTestId",
        "timeoutMs",
        "capture",
        "steps",
    ];
    if !obj.keys().all(|k| allowed.contains(&k.as_str())) {
        return Err("invalid_params");
    }
    let width = match obj.get("width") {
        None => DEFAULT_WIDTH,
        Some(v) => v
            .as_u64()
            .filter(|&n| (320..=2560).contains(&n))
            .map(|n| n as u32)
            .ok_or("invalid_params")?,
    };
    let height = match obj.get("height") {
        None => DEFAULT_HEIGHT,
        Some(v) => v
            .as_u64()
            .filter(|&n| (320..=2000).contains(&n))
            .map(|n| n as u32)
            .ok_or("invalid_params")?,
    };
    let wait_for_test_id = match obj.get("waitForTestId") {
        None => DEFAULT_WAIT_TEST_ID.to_owned(),
        Some(v) => {
            let id = v.as_str().ok_or("invalid_params")?;
            if !validate_test_id(id) {
                return Err("invalid_params");
            }
            id.to_owned()
        }
    };
    let timeout_ms = match obj.get("timeoutMs") {
        None => DEFAULT_TIMEOUT_MS,
        Some(v) => v
            .as_u64()
            .filter(|&n| (1_000..=30_000).contains(&n))
            .ok_or("invalid_params")?,
    };
    let capture = match obj.get("capture") {
        None => true,
        Some(v) => v.as_bool().ok_or("invalid_params")?,
    };
    let mut steps = Vec::new();
    if let Some(raw_steps) = obj.get("steps") {
        let arr = raw_steps.as_array().ok_or("invalid_params")?;
        if arr.len() > MAX_STEPS {
            return Err("invalid_params");
        }
        for item in arr {
            let so = item.as_object().ok_or("invalid_params")?;
            let action = so.get("action").and_then(Value::as_str).ok_or("invalid_params")?;
            match action {
                "click" => {
                    if !so
                        .keys()
                        .all(|k| matches!(k.as_str(), "action" | "testId" | "timeoutMs"))
                    {
                        return Err("invalid_params");
                    }
                    let test_id = so
                        .get("testId")
                        .and_then(Value::as_str)
                        .filter(|s| validate_test_id(s))
                        .ok_or("invalid_params")?;
                    let step_timeout = match so.get("timeoutMs") {
                        None => 3_000u64,
                        Some(v) => v
                            .as_u64()
                            .filter(|&n| (100..=15_000).contains(&n))
                            .ok_or("invalid_params")?,
                    };
                    steps.push(WorkbenchStep::Click {
                        test_id: test_id.to_owned(),
                        timeout_ms: step_timeout,
                    });
                }
                "input" => {
                    if !so
                        .keys()
                        .all(|k| matches!(k.as_str(), "action" | "testId" | "text" | "timeoutMs"))
                    {
                        return Err("invalid_params");
                    }
                    let test_id = so
                        .get("testId")
                        .and_then(Value::as_str)
                        .filter(|s| validate_test_id(s))
                        .ok_or("invalid_params")?;
                    let text = so
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| s.len() <= MAX_INPUT_TEXT_LEN)
                        .ok_or("invalid_params")?;
                    let step_timeout = match so.get("timeoutMs") {
                        None => 3_000u64,
                        Some(v) => v
                            .as_u64()
                            .filter(|&n| (100..=15_000).contains(&n))
                            .ok_or("invalid_params")?,
                    };
                    steps.push(WorkbenchStep::Input {
                        test_id: test_id.to_owned(),
                        text: text.to_owned(),
                        timeout_ms: step_timeout,
                    });
                }
                "wait" => {
                    if !so.keys().all(|k| {
                        matches!(
                            k.as_str(),
                            "action" | "testId" | "state" | "expectedText" | "timeoutMs"
                        )
                    }) {
                        return Err("invalid_params");
                    }
                    let test_id = so
                        .get("testId")
                        .and_then(Value::as_str)
                        .filter(|s| validate_test_id(s))
                        .ok_or("invalid_params")?;
                    let state = so
                        .get("state")
                        .map_or(Some("visible"), Value::as_str)
                        .filter(|s| matches!(*s, "visible" | "hidden" | "text"))
                        .ok_or("invalid_params")?;
                    let expected_text = match so.get("expectedText") {
                        None => None,
                        Some(v) => Some(v.as_str().ok_or("invalid_params")?.to_owned()),
                    };
                    if state == "text" && expected_text.is_none() {
                        return Err("invalid_params");
                    }
                    let step_timeout = match so.get("timeoutMs") {
                        None => 5_000u64,
                        Some(v) => v
                            .as_u64()
                            .filter(|&n| (100..=15_000).contains(&n))
                            .ok_or("invalid_params")?,
                    };
                    steps.push(WorkbenchStep::Wait {
                        test_id: test_id.to_owned(),
                        state: state.to_owned(),
                        expected_text,
                        timeout_ms: step_timeout,
                    });
                }
                "press" => {
                    if !so.keys().all(|k| matches!(k.as_str(), "action" | "key")) {
                        return Err("invalid_params");
                    }
                    let key = so
                        .get("key")
                        .and_then(Value::as_str)
                        .filter(|k| matches!(*k, "Escape" | "Enter" | "Tab" | "Backspace"))
                        .ok_or("invalid_params")?;
                    steps.push(WorkbenchStep::Press {
                        key: key.to_owned(),
                    });
                }
                _ => return Err("invalid_params"),
            }
        }
    }
    Ok(WorkbenchCheckParams {
        width,
        height,
        wait_for_test_id,
        timeout_ms,
        capture,
        steps,
    })
}

fn is_expected_dev_shell_block(diag: &cdp::BrowserDiagnostic) -> bool {
    let mentions_dev_shell = diag
        .url
        .as_deref()
        .is_some_and(|u| u.contains("/__dev/shell/"))
        || diag.message.contains("/__dev/shell/");
    if !mentions_dev_shell {
        return false;
    }
    diag.source == "fetch"
        || (diag.source == "log" && diag.message.contains("ERR_BLOCKED_BY_CLIENT"))
}

impl Service {
    pub(super) async fn workbench_check(
        self: &Arc<Self>,
        view: &str,
        token: Option<&str>,
        p: &Value,
    ) -> RpcResult {
        // 严格限定仅 `--dev-defaults` 模式可用，生产/用户配置模式一律拒绝。
        if !self.ctx.dev_defaults {
            return Err("denied");
        }
        {
            let ctl = self.control.lock().unwrap();
            let _ = ctl.grant(view, token, Instant::now())?;
        }
        if !self.obs.lock().unwrap().connected(view) {
            return Err("target_unavailable");
        }
        let params = parse_params(p)?;
        let Some(addr) = self.web_addr().filter(|a| a.ip().is_loopback()) else {
            return Err("unsupported");
        };
        if !self.is_web_runtime_ready() {
            return Err("runtime_not_ready");
        }
        if self.cdp.browser_path().is_none() {
            return Err("unsupported");
        }

        let viewport = cdp::Viewport {
            width: params.width,
            height: params.height,
            device_scale_factor: 1.0,
        }
        .validate()
        .map_err(|e| e.kind())?;
        let policy = cdp::FetchPolicy::dev_defaults_workbench(addr.port());
        let page = self
            .cdp
            .open_isolated_page(policy, viewport)
            .await
            .map_err(|e| e.kind())?;

        let url = format!("http://127.0.0.1:{}/", addr.port());
        let run_res = run_workbench_session(self, view, &page, &url, &params, viewport).await;
        let _ = page.close().await;
        run_res
    }
}

async fn run_workbench_session(
    svc: &Service,
    view: &str,
    page: &cdp::CdpPage,
    url: &str,
    params: &WorkbenchCheckParams,
    viewport: cdp::Viewport,
) -> RpcResult {
    page.enable_iframe_auto_attach()
        .await
        .map_err(|e| e.kind())?;
    page.navigate(url).await.map_err(|e| e.kind())?;

    // 等待 app-frame.html 内目标就绪节点挂载并可见
    let ready_deadline = Instant::now() + Duration::from_millis(params.timeout_ms);
    let mut ready_obs = cdp::DomNodeObservation {
        match_count: 0,
        text: None,
        visible: false,
    };
    while Instant::now() < ready_deadline {
        if let Ok(obs) = page.query_app_frame_test_id(&params.wait_for_test_id).await {
            ready_obs = obs;
            if ready_obs.match_count == 1 && ready_obs.visible {
                break;
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    let ready_ok = ready_obs.match_count == 1 && ready_obs.visible;
    let iframe_count = page.iframe_count().await.unwrap_or(0);

    // 仅在页面就绪后执行受限枚举交互步骤（全部严格落在 app-frame.html 内）
    let mut step_results = Vec::with_capacity(params.steps.len());
    let mut all_steps_ok = true;
    if ready_ok {
        for (index, step) in params.steps.iter().enumerate() {
            let outcome = match step {
                WorkbenchStep::Click {
                    test_id,
                    timeout_ms,
                } => {
                    let deadline = Instant::now() + Duration::from_millis(*timeout_ms);
                    let clicked = loop {
                        let res = page.click_app_frame_test_id(test_id).await;
                        if matches!(res, Ok(true) | Err(_)) || Instant::now() >= deadline {
                            break res;
                        }
                        tokio::time::sleep(POLL_INTERVAL).await;
                    };
                    match clicked {
                        Ok(true) => json!({
                            "index": index,
                            "action": "click",
                            "testId": test_id,
                            "status": "passed",
                        }),
                        Ok(false) => {
                            all_steps_ok = false;
                            json!({
                                "index": index,
                                "action": "click",
                                "testId": test_id,
                                "status": "failed",
                                "reason": "not_visible_or_not_found",
                            })
                        }
                        Err(err) => {
                            all_steps_ok = false;
                            json!({
                                "index": index,
                                "action": "click",
                                "testId": test_id,
                                "status": "failed",
                                "reason": err.kind(),
                            })
                        }
                    }
                }
                WorkbenchStep::Input {
                    test_id,
                    text,
                    timeout_ms,
                } => {
                    let deadline = Instant::now() + Duration::from_millis(*timeout_ms);
                    let typed = loop {
                        let res = page.input_app_frame_test_id(test_id, text).await;
                        if matches!(res, Ok(true) | Err(_)) || Instant::now() >= deadline {
                            break res;
                        }
                        tokio::time::sleep(POLL_INTERVAL).await;
                    };
                    match typed {
                        Ok(true) => json!({
                            "index": index,
                            "action": "input",
                            "testId": test_id,
                            "status": "passed",
                        }),
                        Ok(false) => {
                            all_steps_ok = false;
                            json!({
                                "index": index,
                                "action": "input",
                                "testId": test_id,
                                "status": "failed",
                                "reason": "not_visible_or_not_found",
                            })
                        }
                        Err(err) => {
                            all_steps_ok = false;
                            json!({
                                "index": index,
                                "action": "input",
                                "testId": test_id,
                                "status": "failed",
                                "reason": err.kind(),
                            })
                        }
                    }
                }
                WorkbenchStep::Wait {
                    test_id,
                    state,
                    expected_text,
                    timeout_ms,
                } => {
                    let deadline = Instant::now() + Duration::from_millis(*timeout_ms);
                    let mut last_obs = cdp::DomNodeObservation {
                        match_count: 0,
                        text: None,
                        visible: false,
                    };
                    let mut matched = false;
                    while Instant::now() < deadline {
                        if let Ok(obs) = page.query_app_frame_test_id(test_id).await {
                            last_obs = obs;
                            matched = match state.as_str() {
                                "visible" => last_obs.match_count == 1 && last_obs.visible,
                                "hidden" => last_obs.match_count == 0 || !last_obs.visible,
                                "text" => {
                                    last_obs.match_count == 1
                                        && last_obs.visible
                                        && expected_text.as_deref().is_some_and(|exp| {
                                            last_obs.text.as_deref().is_some_and(|t| t.contains(exp))
                                        })
                                }
                                _ => false,
                            };
                            if matched {
                                break;
                            }
                        }
                        tokio::time::sleep(POLL_INTERVAL).await;
                    }
                    if !matched {
                        all_steps_ok = false;
                    }
                    json!({
                        "index": index,
                        "action": "wait",
                        "testId": test_id,
                        "state": state,
                        "status": if matched { "passed" } else { "failed" },
                        "observed": {
                            "matchCount": last_obs.match_count,
                            "visible": last_obs.visible,
                            "text": last_obs.text,
                        },
                    })
                }
                WorkbenchStep::Press { key } => match page.press_key(key).await {
                    Ok(()) => json!({
                        "index": index,
                        "action": "press",
                        "key": key,
                        "status": "passed",
                    }),
                    Err(err) => {
                        all_steps_ok = false;
                        json!({
                            "index": index,
                            "action": "press",
                            "key": key,
                            "status": "failed",
                            "reason": err.kind(),
                        })
                    }
                },
            };
            step_results.push(outcome);
            if !all_steps_ok {
                break;
            }
        }
    }

    let artifact = if params.capture {
        let clip = cdp::ScreenshotClip {
            x: 0.0,
            y: 0.0,
            width: viewport.width as f64,
            height: viewport.height as f64,
            scale: 1.0,
        };
        match page.capture_screenshot(clip).await {
            Ok(shot) => Some(
                svc.previews
                    .artifacts
                    .store_workbench(&svc.ctx.cache_dir, view, shot)?,
            ),
            Err(err) => return Err(err.kind()),
        }
    } else {
        None
    };

    let mut errors = Vec::new();
    let mut blocked_dev_shell = 0usize;
    for diag in page.diagnostics() {
        if is_expected_dev_shell_block(&diag) {
            blocked_dev_shell += 1;
            continue;
        }
        if diag.level == "error" {
            errors.push(json!({
                "source": diag.source,
                "level": diag.level,
                "message": diag.message,
                "url": diag.url,
                "line": diag.line,
                "column": diag.column,
            }));
        }
    }

    let passed = ready_ok && iframe_count == 1 && all_steps_ok && errors.is_empty();
    let mut report = json!({
        "status": if passed { "passed" } else { "failed" },
        "mode": "defaults",
        "evidenceSource": "browser",
        "url": url,
        "viewport": {
            "width": viewport.width,
            "height": viewport.height,
        },
        "iframeCount": iframe_count,
        "ready": {
            "testId": params.wait_for_test_id,
            "matchCount": ready_obs.match_count,
            "visible": ready_obs.visible,
            "text": ready_obs.text,
        },
        "steps": step_results,
        "errors": errors,
        "blockedDevShellRequests": blocked_dev_shell,
        "unverified": ["native_desktop_window"],
    });
    if let Some(art) = artifact {
        report["artifact"] = art;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_params_validates_bounds_and_rejects_unknown_fields_and_keys() {
        let defaults = parse_params(&json!({ "viewId": "web-1" })).unwrap();
        assert_eq!(defaults.width, DEFAULT_WIDTH);
        assert_eq!(defaults.height, DEFAULT_HEIGHT);
        assert_eq!(defaults.wait_for_test_id, DEFAULT_WAIT_TEST_ID);
        assert!(defaults.capture);
        assert!(defaults.steps.is_empty());

        let with_steps = parse_params(&json!({
            "viewId": "web-1",
            "width": 1024,
            "height": 768,
            "capture": false,
            "steps": [
                { "action": "click", "testId": "nav-settings-btn" },
                { "action": "wait", "testId": "settings-frame", "state": "visible", "timeoutMs": 3000 },
                { "action": "press", "key": "Escape" },
                { "action": "wait", "testId": "settings-frame", "state": "hidden", "timeoutMs": 3000 },
            ]
        }))
        .unwrap();
        assert_eq!(with_steps.steps.len(), 4);
        assert!(!with_steps.capture);

        // 拒绝非法键、越界尺寸、任意脚本字段与不支持的按键
        assert_eq!(
            parse_params(&json!({ "viewId": "web-1", "eval": "alert(1)" })).unwrap_err(),
            "invalid_params"
        );
        assert_eq!(
            parse_params(&json!({ "viewId": "web-1", "width": 100 })).unwrap_err(),
            "invalid_params"
        );
        assert_eq!(
            parse_params(&json!({
                "viewId": "web-1",
                "steps": [{ "action": "press", "key": "F12" }]
            }))
            .unwrap_err(),
            "invalid_params"
        );
        assert_eq!(
            parse_params(&json!({
                "viewId": "web-1",
                "steps": [{ "action": "click", "testId": "a\"][onclick]" }]
            }))
            .unwrap_err(),
            "invalid_params"
        );
    }

    #[test]
    fn expected_dev_shell_block_filter_only_skips_blocked_dev_shell_endpoints() {
        let fetch_block = cdp::BrowserDiagnostic {
            source: "fetch",
            level: "error",
            message: "blocked request: http://127.0.0.1:8080/__dev/shell/approvals".into(),
            url: Some("http://127.0.0.1:8080/__dev/shell/approvals".into()),
            line: None,
            column: None,
        };
        assert!(is_expected_dev_shell_block(&fetch_block));

        let real_console = cdp::BrowserDiagnostic {
            source: "console",
            level: "error",
            message: "TypeError: undefined is not a function".into(),
            url: None,
            line: None,
            column: None,
        };
        assert!(!is_expected_dev_shell_block(&real_console));

        let external_fetch = cdp::BrowserDiagnostic {
            source: "fetch",
            level: "error",
            message: "blocked request: https://evil.example/exfil".into(),
            url: Some("https://evil.example/exfil".into()),
            line: None,
            column: None,
        };
        assert!(!is_expected_dev_shell_block(&external_fetch));
    }
}
