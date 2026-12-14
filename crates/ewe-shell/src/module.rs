//! `ShellModule`：将 `ewe-shell` 的全部 UI 壳层能力（Layout / Theme / Settings / Keys / Command / Docs）
//! 注册到统一的 `ewe_core::host::HostRegistry`，供 Desktop 与 Web 端共享调用。

use crate::engine::ShellEngine;
use anyhow::Context;
use ewe_core::host::{CommandInvocation, HostModule, HostRegistry, host_methods};
use serde_json::json;
use std::sync::{Arc, Mutex};

pub struct ShellModule {
    shell: Arc<Mutex<ShellEngine>>,
    on_state_changed: Arc<dyn Fn() + Send + Sync>,
}

impl ShellModule {
    pub fn new(
        shell: Arc<Mutex<ShellEngine>>,
        on_state_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            shell,
            on_state_changed,
        }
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
            reg.register_method(
                host_methods::COMMAND_RUN,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    let notify = Arc::clone(&notify);
                    Box::pin(async move {
                        let cmd: CommandInvocation =
                            serde_json::from_value(payload).context("invalid command payload")?;
                        let val = shell.lock().unwrap().dispatch_command(cmd)?;
                        notify();
                        Ok(val)
                    })
                }),
            );
        }

        {
            let shell = Arc::clone(&self.shell);
            reg.register_method(
                host_methods::DOC_READ,
                Arc::new(move |payload| {
                    let shell = Arc::clone(&shell);
                    Box::pin(async move {
                        let doc_id = payload["docId"].as_str().unwrap_or("welcome");
                        shell.lock().unwrap().read_doc(doc_id)
                    })
                }),
            );
        }
    }
}
