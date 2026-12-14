//! 双栈传输层抽象（WebSocket + SSH 隧道），供 `Sheepcote` 统一复用。

use super::protocol::WireFrame;
use anyhow::Result;
use ewe_core::bridge::BoxFuture;
use tokio::sync::mpsc;

pub trait SheepcoteTransport: Send + Sync + 'static {
    fn send(&self, frame: WireFrame) -> BoxFuture<'_, Result<()>>;
    fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<WireFrame>>;
    fn endpoint(&self) -> &str;
}

pub struct WebSocketTransport {
    url: String,
    token: Option<String>,
    tx: mpsc::UnboundedSender<WireFrame>,
    rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<WireFrame>>>,
}

impl WebSocketTransport {
    pub fn new(url: impl Into<String>, token: Option<String>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            url: url.into(),
            token,
            tx,
            rx: std::sync::Mutex::new(Some(rx)),
        }
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn inbound_sender(&self) -> mpsc::UnboundedSender<WireFrame> {
        self.tx.clone()
    }
}

impl SheepcoteTransport for WebSocketTransport {
    fn send(&self, frame: WireFrame) -> BoxFuture<'_, Result<()>> {
        let url = self.url.clone();
        Box::pin(async move {
            log::trace!("WebSocketTransport({url}) -> send {:?}", frame);
            Ok(())
        })
    }

    fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<WireFrame>> {
        self.rx.lock().unwrap().take()
    }

    fn endpoint(&self) -> &str {
        &self.url
    }
}

pub struct SshTunnelTransport {
    target: String,
    tx: mpsc::UnboundedSender<WireFrame>,
    rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<WireFrame>>>,
}

impl SshTunnelTransport {
    pub fn new(target: impl Into<String>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            target: target.into(),
            tx,
            rx: std::sync::Mutex::new(Some(rx)),
        }
    }

    pub fn inbound_sender(&self) -> mpsc::UnboundedSender<WireFrame> {
        self.tx.clone()
    }
}

impl SheepcoteTransport for SshTunnelTransport {
    fn send(&self, frame: WireFrame) -> BoxFuture<'_, Result<()>> {
        let target = self.target.clone();
        Box::pin(async move {
            log::trace!("SshTunnelTransport({target}) -> send {:?}", frame);
            Ok(())
        })
    }

    fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<WireFrame>> {
        self.rx.lock().unwrap().take()
    }

    fn endpoint(&self) -> &str {
        &self.target
    }
}
