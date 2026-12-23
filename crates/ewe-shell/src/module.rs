//! `ShellModule`：将 `ewe-shell` 的全部 UI 壳层能力（Layout / Workspace / Theme / Settings / Keys / Command）
//! 注册到统一的 `ewe_core::host::HostRegistry`，供 Desktop 与 Web 端共享调用。

use crate::engine::ShellEngine;
use crate::workspace::DEFAULT_SIDE_SLOT_ID;
use anyhow::Context;
use ewe_core::host::{CommandInvocation, HostModule, HostRegistry, host_methods};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

pub type SelectConversationCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub struct ShellModule {
    shell: Arc<Mutex<ShellEngine>>,
    on_state_changed: Arc<dyn Fn() + Send + Sync>,
    on_select_conversation: Option<SelectConversationCallback>,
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
        }
    }

    pub fn with_conversation_selector(
        mut self,
        callback: SelectConversationCallback,
    ) -> Self {
        self.on_select_conversation = Some(callback);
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
            reg.register_method(
                host_methods::COMMAND_RUN,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    let select_conv = select_conv.clone();
                    Box::pin(async move {
                        let cmd: CommandInvocation =
                            serde_json::from_value(payload).context("invalid command payload")?;
                        let is_history_go = cmd.name == "workspace.history.go";
                        let val = shell.lock().unwrap().dispatch_command(cmd)?;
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
            reg.register_method(
                host_methods::WORKSPACE_MODE_SET,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    Box::pin(async move {
                        let mode = payload["mode"].as_str().context("missing mode")?;
                        let updated = {
                            let mut guard = shell.lock().unwrap();
                            let m = guard.workspace.set_mode(mode)?;
                            guard.sync_live_snapshot();
                            m
                        };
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
    }
}
