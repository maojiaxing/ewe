//! Sheepcote 管理面只查询 Supervisor；业务面连接受管 Worker 或远端 Cloud。

use anyhow::{Context, Result, anyhow, bail};
use bytes::BytesMut;
use serde::{Deserialize, Serialize};
use sheepcote_core::local_transport::{LocalEndpointKind, LocalStream, PrefixedStream};
use sheepcote_core::ports::{PrincipalRecord, SessionTransport, TransportKind};
use sheepcote_proto::methods::{FeatureFlag, HelloParams, HelloResult};
use sheepcote_proto::rpc::{RpcId, RpcMessage, RpcRequest};
use sheepcote_runtime::{
    InstallMode, ManagedService, ServiceState, SessionConfig, SessionHandle, SessionHandler,
    SessionRegistry, StandardPaths, SupervisorClient, spawn_framed_session,
};
use sheepcote_transport::FramedStreamTransport;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;

/// 供 `ewe` UI 连接 Cloud `/v1/websocket` 的客户端凭据（`role = "member"` 或复合角色）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientTokenFile {
    #[serde(alias = "hub_url")]
    pub cloud_url: String,
    #[serde(default)]
    pub principal_id: Option<String>,
    #[serde(default)]
    pub bearer_token: Option<String>,
    #[serde(default, alias = "hub_tls_fingerprint")]
    pub cloud_tls_fingerprint: Option<String>,
}

/// ewe 只读取客户端凭据，节点身份与反向隧道由受管 Worker 自行维护。
pub fn load_client_token(state_dir: &Path) -> Option<ClientTokenFile> {
    let raw = std::fs::read(state_dir.join("client_token.json")).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// 只有首次请求本地节点且管理端点确实不存在时才经过 Launcher。
/// service.start 会覆盖用户的临时 stop 意图，不能拿它当重连操作。
pub(super) async fn worker_generation(
    paths: &StandardPaths,
    old_dir: &Path,
    allow_launch: bool,
) -> Result<String> {
    let client =
        SupervisorClient::new(paths.runtime_dir.clone()).with_timeout(Duration::from_secs(3));
    let status = match client.service_status(ManagedService::Worker).await {
        Ok(status) => status,
        Err(err)
            if allow_launch
                && err.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
                }) =>
        {
            if paths.mode == InstallMode::System
                || paths.systemd_unit_path.as_ref().is_some_and(|p| p.exists())
            {
                bail!("请通过系统服务管理器启动 Sheepcote Supervisor：{err:#}");
            }
            // 首次迁移必须由用户明确选择旧业务目录，不能让新版 Worker 在另一处悄悄开空库。
            if ["worker_sessions.redb", "node_token.json", "worker.toml"]
                .iter()
                .any(|name| old_dir.join(name).exists())
            {
                bail!(
                    "检测到旧节点数据 {}，请先核对 sheepcote.toml 的 [worker].state_dir 并手动执行 sheepcote supervisor start",
                    old_dir.display()
                );
            }
            let output = tokio::time::timeout(
                Duration::from_secs(20),
                tokio::process::Command::new(&paths.launcher_bin)
                    .args(["supervisor", "start"])
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .context("等待 Sheepcote Launcher 超时")?
            .with_context(|| {
                format!(
                    "请先安装 Sheepcote Launcher 和 Runtime：{}",
                    paths.launcher_bin.display()
                )
            })?;
            if !output.status.success() {
                bail!(
                    "sheepcote supervisor start 失败 ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            client.service_status(ManagedService::Worker).await?
        }
        Err(err) => return Err(err),
    };
    if !status.desired_running {
        bail!("Sheepcote Worker 已停止或禁用；如需本机节点请执行 sheepcote worker start");
    }
    if !status.ready || status.state != ServiceState::Running {
        bail!(
            "Sheepcote Worker 尚未就绪 ({:?}): {}",
            status.state,
            status.last_error.as_deref().unwrap_or("等待 Supervisor")
        );
    }
    status.generation.context("Supervisor 未返回 Worker 代次")
}

/// 通过 WorkerRpc 的 system.hello 协商 FramedBinary，保留紧随握手返回的首帧。
pub async fn connect_local_ipc_framed(
    runtime_dir: &Path,
    client_name: &str,
) -> Result<(Box<dyn SessionTransport>, HelloResult)> {
    let mut stream = LocalStream::connect_in_dir(runtime_dir, LocalEndpointKind::WorkerRpc)
        .await
        .with_context(|| format!("连接本机 LocalIpc 失败: {}", runtime_dir.display()))?;

    let hello_params = HelloParams {
        client_name: Some(client_name.to_string()),
        protocol_generation: Some(1),
        features: vec![
            FeatureFlag::FramedBinary,
            FeatureFlag::AutomaticInput,
            FeatureFlag::ResizeNotifications,
            FeatureFlag::LongPoll,
            FeatureFlag::ExecStderrFrame,
        ],
        ..HelloParams::default()
    };
    let req = RpcRequest::new(
        RpcId::String("hello-upgrade".into()),
        "system.hello",
        serde_json::to_value(hello_params)?,
    );
    let mut out = serde_json::to_vec(&req)?;
    out.push(b'\n');
    stream.write_all(&out).await?;
    stream.flush().await?;

    // 按字节读到首个 `\n`，把后续可能紧跟的 Framed 字节无损保留在 `BytesMut` 中
    let mut buf = BytesMut::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let resp_line = loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            break buf.split_to(pos + 1);
        }
        if buf.len() > sheepcote_proto::frame::MAX_CH0_FRAME_LEN {
            bail!("LocalIpc system.hello 响应超限");
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            bail!("LocalIpc 在 system.hello 完成前关闭");
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let msg = RpcMessage::parse_slice(resp_line.as_ref().trim_ascii())
        .map_err(|e| anyhow!("解析 LocalIpc system.hello 响应失败: {e}"))?;
    let resp = match msg {
        RpcMessage::Response(r) => r,
        _ => bail!("LocalIpc system.hello 收到非 Response 报文"),
    };
    if let Some(err) = resp.error {
        bail!("LocalIpc system.hello 失败: {} ({})", err.message, err.code);
    }
    let val = resp.result.context("LocalIpc system.hello 返回空 result")?;
    let hello: HelloResult = serde_json::from_value(val).context("解析 HelloResult 失败")?;

    if !hello.features.contains(&FeatureFlag::FramedBinary) {
        bail!("Worker 未协商 FramedBinary");
    }
    let prefixed = PrefixedStream::new(buf, stream);
    let transport: Box<dyn SessionTransport> =
        Box::new(FramedStreamTransport::new(TransportKind::Local, prefixed));
    Ok((transport, hello))
}

/// 建立面向 Sheepcote Cloud 的标准帧化 WebSocket 客户端连接。
pub async fn connect_cloud_websocket(
    cloud_url: &str,
    bearer_token: Option<&str>,
    expected_tls_fingerprint: Option<&str>,
) -> Result<Box<dyn SessionTransport>> {
    sheepcote_transport::install_ring_crypto_provider();
    sheepcote_transport::http::client::connect_ws_direct(
        cloud_url,
        bearer_token,
        expected_tls_fingerprint,
        None,
    )
    .await
}

/// 轻量级本机 Sheepcote Worker RPC 客户端（供 `ewe subagent mcp` 等受控子进程复用单条 LocalIpc 会话）。
pub struct LocalWorkerRpcClient {
    client_name: String,
    session: AsyncMutex<Option<(PathBuf, SessionHandle)>>,
}

struct RejectInboundHandler;

#[async_trait::async_trait]
impl SessionHandler for RejectInboundHandler {
    async fn handle_request(
        &self,
        _session: SessionHandle,
        req: sheepcote_proto::rpc::RpcRequest,
    ) -> sheepcote_proto::rpc::RpcResponse {
        sheepcote_proto::rpc::RpcResponse::err(
            Some(req.id),
            sheepcote_proto::rpc::RpcError::from_kind(
                sheepcote_proto::rpc::ErrorKind::NotFound,
                "mcp client does not accept inbound rpc",
            ),
        )
    }
}

impl LocalWorkerRpcClient {
    pub fn new(client_name: impl Into<String>) -> Self {
        Self {
            client_name: client_name.into(),
            session: AsyncMutex::new(None),
        }
    }

    pub async fn call_rpc(
        &self,
        runtime_dir: &Path,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let mut guard = self.session.lock().await;
        let need_connect = match guard.as_ref() {
            Some((dir, _)) => dir != runtime_dir,
            None => true,
        };
        if need_connect {
            let (transport, hello) = tokio::time::timeout(
                Duration::from_secs(5),
                connect_local_ipc_framed(runtime_dir, &self.client_name),
            )
            .await
            .context("连接本机 Worker LocalIpc 超时")??;
            let sess = spawn_framed_session(
                PrincipalRecord::local_admin(),
                transport,
                Arc::new(RejectInboundHandler),
                SessionRegistry::new(),
                SessionConfig::client_default(),
            );
            sess.set_negotiated_features(hello.features);
            *guard = Some((runtime_dir.to_path_buf(), sess));
        }
        let sess = guard.as_ref().unwrap().1.clone();
        match tokio::time::timeout(Duration::from_secs(30), sess.call_rpc(method, params)).await {
            Ok(Ok(resp)) => {
                if let Some(err) = resp.error {
                    bail!("{} ({})", err.message, err.code);
                }
                Ok(resp.result.unwrap_or(serde_json::Value::Null))
            }
            Ok(Err(err)) => {
                let msg = err.to_string();
                if msg.contains("closed") || msg.contains("broken") {
                    *guard = None;
                }
                Err(anyhow!("调用本机 Worker RPC `{method}` 失败: {msg}"))
            }
            Err(_) => {
                *guard = None;
                bail!("调用本机 Worker RPC `{method}` 超时")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legacy_worker_data_blocks_implicit_cold_start() {
        let root = std::env::temp_dir().join(format!("ewe-old-data-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let paths = StandardPaths::for_custom_root(&root, InstallMode::User);
        let db = root.join("worker_sessions.redb");
        std::fs::write(&db, "history").unwrap();
        let err = worker_generation(&paths, &root, true).await.unwrap_err();
        assert!(err.to_string().contains("旧节点数据"), "{err:#}");
        assert_eq!(std::fs::read_to_string(db).unwrap(), "history");
        std::fs::remove_dir_all(root).unwrap();
    }
}
