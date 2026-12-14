//! 通用终端会话与状态机（后端无关，由任意 `Bridge` 驱动更新并同步到 `LiveSnapshotStore`）。

use crate::{
    bridge::TerminalStatus,
    host::{HostModule, HostRegistry, host_methods},
    snapshot::{LiveSnapshotStore, topics},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalSession {
    pub id: String,
    pub machine_id: String,
    #[serde(default)]
    pub title: String,
    pub status: TerminalStatus,
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub channel: Option<u32>,
}

#[derive(Debug, Default)]
pub struct TerminalManager {
    sessions: BTreeMap<String, TerminalSession>,
}

impl TerminalManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn list(&self) -> Vec<TerminalSession> {
        self.sessions.values().cloned().collect()
    }

    pub fn upsert_status(
        &mut self,
        machine_id: impl Into<String>,
        terminal_id: impl Into<String>,
        status: TerminalStatus,
        turn: u64,
    ) {
        let id = terminal_id.into();
        let entry = self
            .sessions
            .entry(id.clone())
            .or_insert_with(|| TerminalSession {
                id,
                machine_id: machine_id.into(),
                title: String::new(),
                status,
                turn,
                channel: None,
            });
        entry.status = status;
        entry.turn = turn;
    }

    pub fn sync_snapshot(&self, snapshots: &mut LiveSnapshotStore) {
        snapshots.publish(topics::TERMINALS, json!(self.list()));
    }
}

pub struct TerminalModule {
    manager: Arc<Mutex<TerminalManager>>,
}

impl TerminalModule {
    pub fn new(manager: Arc<Mutex<TerminalManager>>) -> Self {
        Self { manager }
    }
}

impl HostModule for TerminalModule {
    fn name(&self) -> &'static str {
        "terminal"
    }

    fn register(&self, reg: &mut HostRegistry) {
        let manager = Arc::clone(&self.manager);
        reg.register_method(
            host_methods::TERMINAL_LIST,
            Arc::new(move |_| {
                let manager = Arc::clone(&manager);
                Box::pin(async move { Ok(json!(manager.lock().unwrap().list())) })
            }),
        );
    }
}
