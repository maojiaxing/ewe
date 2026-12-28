//! `ShellModule`：将 `ewe-shell` 的全部 UI 壳层能力（Layout / Workspace / Theme / Settings / Keys / Command）
//! 注册到统一的 `ewe_core::host::HostRegistry`，供 Desktop 与 Web 端共享调用。

use crate::engine::ShellEngine;
use crate::workspace::DEFAULT_SIDE_SLOT_ID;
use anyhow::Context;
use ewe_core::host::{CommandInvocation, HostModule, HostRegistry, host_methods};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

pub type SelectConversationCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type ModeChangedCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub struct ShellModule {
    shell: Arc<Mutex<ShellEngine>>,
    on_state_changed: Arc<dyn Fn() + Send + Sync>,
    on_select_conversation: Option<SelectConversationCallback>,
    on_mode_changed: Option<ModeChangedCallback>,
}

impl ShellModule {
    pub fn new(
        shell: Arc<Mutex<ShellEngine>>,
        on_state_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            shell,
            on_state_changed,
            on_select_conversation: None,
            on_mode_changed: None,
        }
    }

    pub fn with_conversation_selector(
        mut self,
        callback: SelectConversationCallback,
    ) -> Self {
        self.on_select_conversation = Some(callback);
        self
    }

    pub fn with_mode_change_handler(mut self, callback: ModeChangedCallback) -> Self {
        self.on_mode_changed = Some(callback);
        self
    }
}

impl HostModule for ShellModule {
    fn name(&self) -> &'static str {
        "shell"
    }

    fn register(&self, reg: &mut HostRegistry) {
        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::STATE_GET,
                Arc::new(move |_| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move { Ok(json!(shell.lock().unwrap().snapshot())) })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::THEME_GET,
                Arc::new(move |_| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move { Ok(json!(shell.lock().unwrap().resolve_theme())) })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::OPTIONS_GET,
                Arc::new(move |_| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move { Ok(json!(shell.lock().unwrap().active_option_values())) })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::SETTINGS_GET,
                Arc::new(move |_| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move { Ok(json!(shell.lock().unwrap().settings.clone())) })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            let notify = Arc::clone(&self.on_state_changed);
            reg.register_method(
                host_methods::SETTINGS_SET,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    Box::pin(async move {
                        let key = payload["key"].as_str().unwrap_or("");
                        let value = payload["value"].clone();
                        let updated = shell.lock().unwrap().update_setting(key, value)?;
                        notify();
                        Ok(updated)
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::KEYS_GET,
                Arc::new(move |_| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move { Ok(json!(shell.lock().unwrap().keys.clone())) })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            let notify = Arc::clone(&self.on_state_changed);
            let select_conv = self.on_select_conversation.clone();
            let mode_changed = self.on_mode_changed.clone();
            reg.register_method(
                host_methods::COMMAND_RUN,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    let select_conv = select_conv.clone();
                    let mode_changed = mode_changed.clone();
                    Box::pin(async move {
                        let cmd: CommandInvocation =
                            serde_json::from_value(payload).context("invalid command payload")?;
                        let is_history_go = cmd.name == "workspace.history.go";
                        let is_mode_cmd = cmd.name == "workspace.mode.set"
                            || cmd.name == "workspace.mode.toggle";
                        let val = shell.lock().unwrap().dispatch_command(cmd)?;
                        if is_mode_cmd
                            && let Some(cb) = &mode_changed
                            && let Some(mode) = val["mode"].as_str()
                        {
                            cb(mode);
                        }
                        if is_history_go
                            && let Some(cb) = &select_conv
                            && val["entry"]["surface"].as_str() == Some("pane-chat")
                            && let Some(cid) = val["entry"]["conversationId"].as_str()
                        {
                            cb(cid);
                        }
                        notify();
                        Ok(val)
                    })
                }),
            );
        }

        // Workspace RPCs (v1.workspace.*)
        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::WORKSPACE_MODE_GET,
                Arc::new(move |_| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move {
                        let mode = shell.lock().unwrap().workspace.mode().to_string();
                        Ok(json!({ "mode": mode }))
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            let notify = Arc::clone(&self.on_state_changed);
            let mode_changed = self.on_mode_changed.clone();
            reg.register_method(
                host_methods::WORKSPACE_MODE_SET,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    let mode_changed = mode_changed.clone();
                    Box::pin(async move {
                        let mode = payload["mode"].as_str().context("missing mode")?;
                        let updated = {
                            let mut guard = shell.lock().unwrap();
                            let m = guard.workspace.set_mode(mode)?;
                            guard.sync_live_snapshot();
                            m
                        };
                        if let Some(cb) = &mode_changed {
                            cb(&updated);
                        }
                        notify();
                        Ok(json!({ "mode": updated }))
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            let notify = Arc::clone(&self.on_state_changed);
            reg.register_method(
                host_methods::WORKSPACE_DETAILS_SET,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    Box::pin(async move {
                        let open = payload["open"].as_bool().context("missing open")?;
                        let chrome = {
                            let mut guard = shell.lock().unwrap();
                            guard.workspace.set_details_open(open);
                            guard.sync_live_snapshot();
                            guard.chrome_view_model()
                        };
                        notify();
                        Ok(json!({ "open": chrome.details_open, "chrome": chrome }))
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            let notify = Arc::clone(&self.on_state_changed);
            reg.register_method(
                host_methods::WORKSPACE_DETAILS_TOGGLE,
                Arc::new(move |_| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    Box::pin(async move {
                        let chrome = {
                            let mut guard = shell.lock().unwrap();
                            let currently_open = guard.chrome_view_model().details_open;
                            guard.workspace.toggle_details(currently_open);
                            guard.sync_live_snapshot();
                            guard.chrome_view_model()
                        };
                        notify();
                        Ok(json!({ "open": chrome.details_open, "chrome": chrome }))
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::WORKSPACE_PANELS_LIST,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move {
                        let slot = payload["slot"].as_str();
                        let snap = shell.lock().unwrap().workspace_panels_snapshot(slot);
                        Ok(json!(snap))
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            let notify = Arc::clone(&self.on_state_changed);
            reg.register_method(
                host_methods::WORKSPACE_PANEL_OPEN,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    Box::pin(async move {
                        let slot = payload["slot"]
                            .as_str()
                            .unwrap_or(DEFAULT_SIDE_SLOT_ID);
                        let panel_id = payload["panelId"].as_str();
                        let panel_payload =
                            payload.get("payload").cloned().filter(|v| !v.is_null());
                        let expanded = payload.get("expanded").and_then(Value::as_bool);
                        let snap = {
                            let mut guard = shell.lock().unwrap();
                            let authored = guard.active_layout().clone();
                            guard.workspace.open_panel(
                                &authored,
                                slot,
                                panel_id,
                                panel_payload,
                                expanded,
                            );
                            guard.sync_live_snapshot();
                            guard.workspace_panels_snapshot(Some(slot))
                        };
                        notify();
                        Ok(json!(snap))
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            let notify = Arc::clone(&self.on_state_changed);
            reg.register_method(
                host_methods::WORKSPACE_PANEL_EXPAND,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    Box::pin(async move {
                        let slot = payload["slot"]
                            .as_str()
                            .unwrap_or(DEFAULT_SIDE_SLOT_ID);
                        let expanded = payload["expanded"]
                            .as_bool()
                            .context("missing expanded")?;
                        let snap = {
                            let mut guard = shell.lock().unwrap();
                            let active_surface = guard.active_primary_surface();
                            let authored = guard.active_layout().clone();
                            guard.workspace.set_expanded(
                                &authored,
                                slot,
                                expanded,
                                &active_surface,
                            );
                            guard.sync_live_snapshot();
                            guard.workspace_panels_snapshot(Some(slot))
                        };
                        notify();
                        Ok(json!(snap))
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            let notify = Arc::clone(&self.on_state_changed);
            reg.register_method(
                host_methods::WORKSPACE_PANEL_CLOSE,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    Box::pin(async move {
                        let slot = payload["slot"]
                            .as_str()
                            .unwrap_or(DEFAULT_SIDE_SLOT_ID);
                        let panel_id = payload["panelId"].as_str();
                        let snap = {
                            let mut guard = shell.lock().unwrap();
                            guard.workspace.close_panel(slot, panel_id);
                            guard.sync_live_snapshot();
                            guard.workspace_panels_snapshot(Some(slot))
                        };
                        notify();
                        Ok(json!(snap))
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            let notify = Arc::clone(&self.on_state_changed);
            let select_conv = self.on_select_conversation.clone();
            reg.register_method(
                host_methods::WORKSPACE_HISTORY_GO,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    let select_conv = select_conv.clone();
                    Box::pin(async move {
                        let delta = payload["delta"].as_i64().context("missing delta")? as i32;
                        let (entry, chrome) = {
                            let mut guard = shell.lock().unwrap();
                            let entry = guard.navigate_history(delta);
                            let chrome = guard.chrome_view_model();
                            (entry, chrome)
                        };
                        if let Some(ref e) = entry
                            && e.surface == "pane-chat"
                            && let Some(ref cid) = e.conversation_id
                            && let Some(cb) = &select_conv
                        {
                            cb(cid);
                        }
                        notify();
                        Ok(json!({ "entry": entry, "chrome": chrome }))
                    })
                }),
            );
        }

        // pixelEwe 伴随体坐标与策略持久化（$XDG_STATE_HOME/ewe/companion.json）
        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::COMPANION_STATE_GET,
                Arc::new(move |_| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move {
                        let path = shell.lock().unwrap().state_dir.join("companion.json");
                        let state = std::fs::read_to_string(&path)
                            .ok()
                            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                            .filter(|v| v.is_object())
                            .unwrap_or_else(|| {
                                json!({
                                    "hidden": false,
                                    "muted": false,
                                    "lifecyclePolicy": "follow_main_window"
                                })
                            });
                        Ok(state)
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::COMPANION_STATE_SET,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move {
                        let path = shell.lock().unwrap().state_dir.join("companion.json");
                        let mut current = std::fs::read_to_string(&path)
                            .ok()
                            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                            .and_then(|v| v.as_object().cloned())
                            .unwrap_or_default();
                        if let Some(patch) = payload.as_object() {
                            const ALLOWED_KEYS: &[&str] = &[
                                "displayId",
                                "x",
                                "y",
                                "screenW",
                                "screenH",
                                "hidden",
                                "muted",
                                "lifecyclePolicy",
                                "l2Bounds",
                            ];
                            for (k, v) in patch {
                                if ALLOWED_KEYS.contains(&k.as_str()) {
                                    current.insert(k.clone(), v.clone());
                                }
                            }
                        }
                        if let Some(parent) = path.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        let merged = Value::Object(current);
                        ewe_core::copy_store::write_atomic(
                            &path,
                            &serde_json::to_vec_pretty(&merged)?,
                        )?;
                        Ok(merged)
                    })
                }),
            );
        }

        // 常驻 ShellEngine 直出脱敏 UI 现场快照（非 DevTools 模式同样可用）
        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::COMPANION_UI_CONTEXT_GET,
                Arc::new(move |_| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move {
                        let guard = shell.lock().unwrap();
                        let chrome = guard.chrome_view_model();
                        let mut slots = Vec::new();
                        if !chrome.sidebar_hidden {
                            slots.push("navigator".to_string());
                        }
                        slots.push(chrome.active_surface.clone());
                        if chrome.details_open {
                            slots.push("pane-details".to_string());
                        }
                        if chrome.side_open {
                            slots.push("workspace-side".to_string());
                        }
                        Ok(json!({
                            "workspaceMode": chrome.mode,
                            "activeSurface": chrome.active_surface,
                            "activePanelId": chrome.active_panel_id,
                            "layoutSlots": slots,
                            "devDefaults": guard.read_only_config,
                        }))
                    })
                }),
            );
        }
    }
}
