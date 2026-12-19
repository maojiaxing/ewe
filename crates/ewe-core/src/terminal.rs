//! 通用终端会话与状态机（后端无关，由任意 `Bridge` 驱动更新并同步到 `LiveSnapshotStore`）。

use crate::{
    bridge::{Bridge, TerminalStatus},
    host::{HostModule, HostRegistry, host_methods},
    snapshot::{LiveSnapshotStore, topics},
};
use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
        let mid = machine_id.into();
        match self.sessions.get_mut(&id) {
            Some(entry) => {
                if entry.machine_id.is_empty() && !mid.is_empty() {
                    entry.machine_id = mid;
                }
                if turn >= entry.turn {
                    entry.status = status;
                    entry.turn = turn;
                }
            }
            None => {
                self.sessions.insert(
                    id.clone(),
                    TerminalSession {
                        id,
                        machine_id: mid,
                        title: String::new(),
                        status,
                        turn,
                        channel: None,
                    },
                );
            }
        }
    }

    pub fn remove(&mut self, terminal_id: &str) -> bool {
        self.sessions.remove(terminal_id).is_some()
    }

    pub fn replace_from_list(&mut self, items: Vec<TerminalSession>) {
        self.sessions.clear();
        for item in items {
            self.sessions.insert(item.id.clone(), item);
        }
    }

    pub fn sync_snapshot(&self, snapshots: &mut LiveSnapshotStore) {
        snapshots.publish(topics::TERMINALS, json!(self.list()));
    }
}

pub struct TerminalModule {
    manager: Arc<Mutex<TerminalManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    bridge: Option<Arc<dyn Bridge>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
}

impl TerminalModule {
    pub fn new(
        manager: Arc<Mutex<TerminalManager>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        bridge: Option<Arc<dyn Bridge>>,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            manager,
            snapshots,
            bridge,
            on_changed,
        }
    }
}

impl HostModule for TerminalModule {
    fn name(&self) -> &'static str {
        "terminal"
    }

    fn register(&self, reg: &mut HostRegistry) {
        {
            let manager = Arc::clone(&self.manager);
            reg.register_method(
                host_methods::TERMINAL_LIST,
                Arc::new(move |_| {
                    let manager = Arc::clone(&manager);
                    Box::pin(async move { Ok(json!(manager.lock().unwrap().list())) })
                }),
            );
        }

        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::TERMINAL_RUN,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let Some(br) = bridge else {
                            bail!("当前未挂载终端后端 Bridge");
                        };
                        let params = if payload.is_object() {
                            payload
                        } else {
                            Value::Object(Default::default())
                        };
                        let res = br.rpc("terminal.run", params).await?;
                        if let Some(tid) = res.get("terminal_id").and_then(Value::as_str) {
                            let mid = res
                                .get("machine_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let mut guard = manager.lock().unwrap();
                            guard.upsert_status(mid, tid, TerminalStatus::Idle, 0);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            drop(guard);
                            on_changed();
                        }
                        Ok(res)
                    })
                }),
            );
        }

        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::TERMINAL_KILL,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let Some(br) = bridge else {
                            bail!("当前未挂载终端后端 Bridge");
                        };
                        let terminal_id = payload["terminal_id"]
                            .as_str()
                            .or_else(|| payload["terminalId"].as_str())
                            .context("缺少 terminal_id")?
                            .to_string();
                        let mut params = json!({ "terminal_id": terminal_id });
                        if let Some(machine) = payload
                            .get("machine")
                            .or_else(|| payload.get("machine_id"))
                            .or_else(|| payload.get("machineId"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            params["machine"] = json!(machine);
                        }
                        let res = br.rpc("terminal.kill", params).await?;
                        {
                            let mut guard = manager.lock().unwrap();
                            guard.remove(&terminal_id);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                        }
                        on_changed();
                        Ok(res)
                    })
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_status_does_not_regress_older_turn_and_fills_machine_id() {
        let mut mgr = TerminalManager::new();
        mgr.upsert_status("", "t1", TerminalStatus::Working, 2);
        mgr.upsert_status("m1", "t1", TerminalStatus::Idle, 0);
        let list = mgr.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].status, TerminalStatus::Working);
        assert_eq!(list[0].turn, 2);
        assert_eq!(list[0].machine_id, "m1");

        mgr.upsert_status("m1", "t1", TerminalStatus::Done, 3);
        assert_eq!(mgr.list()[0].status, TerminalStatus::Done);
    }
}
