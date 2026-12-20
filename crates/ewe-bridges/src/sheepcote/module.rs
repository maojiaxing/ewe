//! `SheepcoteModule`：实现 `ewe_core::host::HostModule`，向统一的 `HostRegistry`
//! 暴露 `v1.cloud.*` 通用原语（并保留 `v1.hub.*` 兼容别名）。

use super::client::Sheepcote;
use super::protocol::AgentTurnClientFrame;
use anyhow::Context;
use ewe_core::host::{HostModule, HostRegistry, host_methods};
use serde_json::Value;
use std::sync::Arc;

pub struct SheepcoteModule {
    client: Arc<Sheepcote>,
}

impl SheepcoteModule {
    pub fn new(client: Arc<Sheepcote>) -> Self {
        Self { client }
    }
}

impl HostModule for SheepcoteModule {
    fn name(&self) -> &'static str {
        "bridge:sheepcote"
    }

    fn register(&self, reg: &mut HostRegistry) {
        for method_name in [host_methods::CLOUD_RPC, host_methods::HUB_RPC] {
            let client = Arc::clone(&self.client);
            reg.register_method(
                method_name,
                Arc::new(move |payload| {
                    let client = Arc::clone(&client);
                    Box::pin(async move {
                        let method = payload["method"]
                            .as_str()
                            .context("缺少 payload.method")?
                            .to_string();
                        let params = payload.get("params").cloned().unwrap_or(Value::Null);
                        client.rpc_call(&method, params).await
                    })
                }),
            );
        }

        for method_name in [
            host_methods::CLOUD_STREAM_SEND,
            host_methods::HUB_STREAM_SEND,
        ] {
            let client = Arc::clone(&self.client);
            reg.register_method(
                method_name,
                Arc::new(move |payload| {
                    let client = Arc::clone(&client);
                    Box::pin(async move {
                        let raw_ch = payload["channel"]
                            .as_u64()
                            .context("缺少 payload.channel")?;
                        let channel =
                            u32::try_from(raw_ch).context("payload.channel 超出 u32 范围")?;
                        let frame: AgentTurnClientFrame = serde_json::from_value(
                            payload
                                .get("frame")
                                .cloned()
                                .context("缺少 payload.frame")?,
                        )?;
                        client.send_turn_frame(channel, frame).await?;
                        Ok(serde_json::json!({ "ok": true }))
                    })
                }),
            );
        }

        for method_name in [
            host_methods::CLOUD_EVENTS_POLL,
            host_methods::HUB_EVENTS_POLL,
        ] {
            let client = Arc::clone(&self.client);
            reg.register_method(
                method_name,
                Arc::new(move |_| {
                    let client = Arc::clone(&client);
                    Box::pin(async move { client.poll_events_raw().await })
                }),
            );
        }

        // 受控生命周期动作：仅由内置受信任界面调用，普通 Mod 不得通过能力检查调用
        {
            let client = Arc::clone(&self.client);
            reg.register_method(
                host_methods::CONNECTION_WORKER_UPDATE,
                Arc::new(move |_| {
                    let client = Arc::clone(&client);
                    Box::pin(async move {
                        let generation = client.update_embedded_worker().await?;
                        Ok(serde_json::json!({ "ok": true, "generation": generation }))
                    })
                }),
            );
        }
        {
            let client = Arc::clone(&self.client);
            reg.register_method(
                host_methods::CONNECTION_WORKER_STOP,
                Arc::new(move |_| {
                    let client = Arc::clone(&client);
                    Box::pin(async move {
                        let stopped = client.stop_embedded_worker().await?;
                        Ok(serde_json::json!({ "ok": stopped }))
                    })
                }),
            );
        }
    }
}
