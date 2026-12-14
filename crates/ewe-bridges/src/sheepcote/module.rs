//! `SheepcoteModule`：实现 `ewe_core::host::HostModule`，向统一的 `HostRegistry`
//! 暴露 3 个 Sheepcote 通用原语（`v1.hub.rpc`、`v1.hub.stream.send`、`v1.hub.events.poll`）。

use super::client::Sheepcote;
use super::protocol::AgentTurnClientFrame;
use anyhow::Context;
use ewe_core::host::{HostModule, HostRegistry, host_methods};
use serde_json::Value;
use std::sync::Arc;

pub struct SheepcoteModule {
    hub: Arc<Sheepcote>,
}

impl SheepcoteModule {
    pub fn new(hub: Arc<Sheepcote>) -> Self {
        Self { hub }
    }
}

impl HostModule for SheepcoteModule {
    fn name(&self) -> &'static str {
        "bridge:sheepcote"
    }

    fn register(&self, reg: &mut HostRegistry) {
        {
            let hub = Arc::clone(&self.hub);
            reg.register_method(
                host_methods::HUB_RPC,
                Arc::new(move |payload| {
                    let hub = Arc::clone(&hub);
                    Box::pin(async move {
                        let method = payload["method"]
                            .as_str()
                            .context("缺少 payload.method")?
                            .to_string();
                        let params = payload.get("params").cloned().unwrap_or(Value::Null);
                        hub.rpc_call(&method, params).await
                    })
                }),
            );
        }

        {
            let hub = Arc::clone(&self.hub);
            reg.register_method(
                host_methods::HUB_STREAM_SEND,
                Arc::new(move |payload| {
                    let hub = Arc::clone(&hub);
                    Box::pin(async move {
                        let channel = payload["channel"]
                            .as_u64()
                            .context("缺少 payload.channel")? as u32;
                        let frame: AgentTurnClientFrame = serde_json::from_value(
                            payload.get("frame").cloned().context("缺少 payload.frame")?,
                        )?;
                        hub.send_turn_frame(channel, frame).await?;
                        Ok(serde_json::json!({ "ok": true }))
                    })
                }),
            );
        }

        {
            let hub = Arc::clone(&self.hub);
            reg.register_method(
                host_methods::HUB_EVENTS_POLL,
                Arc::new(move |_| {
                    let hub = Arc::clone(&hub);
                    Box::pin(async move { hub.poll_events_raw().await })
                }),
            );
        }
    }
}
