//! `Project` 领域模型（类似 Claude Projects：上下文指令、知识引用、机器/工作区绑定与默认 Bot）。
//!
//! 权威模型与标准 `v1.projects.*` 能力归属 `ewe-core`；
//! 具体持久化与同步由对应 `ewe-bridges`（如 Sheepcote `store.*` / `project.*`）落地。

use crate::{
    host::{HostModule, HostRegistry, host_methods},
    snapshot::{LiveSnapshotStore, topics},
};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 项目级系统指令（发起对话时自动注入上下文）
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub workspace_path: Option<String>,
    #[serde(default)]
    pub default_bot_id: Option<String>,
    #[serde(default)]
    pub knowledge_refs: Vec<String>,
    #[serde(default)]
    pub metadata: Value,
}

#[derive(Debug, Default)]
pub struct ProjectStore {
    items: BTreeMap<String, Project>,
}

impl ProjectStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn list(&self) -> Vec<Project> {
        self.items.values().cloned().collect()
    }

    pub fn get(&self, id: &str) -> Option<Project> {
        self.items.get(id).cloned()
    }

    pub fn upsert(&mut self, project: Project) -> Project {
        self.items.insert(project.id.clone(), project.clone());
        project
    }

    pub fn delete(&mut self, id: &str) -> Option<Project> {
        self.items.remove(id)
    }

    pub fn sync_snapshot(&self, snapshots: &mut LiveSnapshotStore) {
        snapshots.publish(topics::PROJECTS, json!(self.list()));
    }
}

pub struct ProjectModule {
    store: Arc<Mutex<ProjectStore>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
}

impl ProjectModule {
    pub fn new(
        store: Arc<Mutex<ProjectStore>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            store,
            snapshots,
            on_changed,
        }
    }
}

impl HostModule for ProjectModule {
    fn name(&self) -> &'static str {
        "projects"
    }

    fn register(&self, reg: &mut HostRegistry) {
        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::PROJECTS_LIST,
                Arc::new(move |_| {
                    let store = Arc::clone(&store);
                    Box::pin(async move { Ok(json!(store.lock().unwrap().list())) })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::PROJECTS_GET,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    Box::pin(async move {
                        let id = payload["id"].as_str().context("缺少 payload.id")?;
                        let proj = store
                            .lock()
                            .unwrap()
                            .get(id)
                            .with_context(|| format!("Project 不存在: {id}"))?;
                        Ok(json!(proj))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::PROJECTS_UPSERT,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let project: Project = serde_json::from_value(payload)
                            .context("解析 Project 定义失败")?;
                        let saved = {
                            let mut guard = store.lock().unwrap();
                            let saved = guard.upsert(project);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            saved
                        };
                        on_changed();
                        Ok(json!(saved))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::PROJECTS_DELETE,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let id = payload["id"].as_str().context("缺少 payload.id")?;
                        let removed = {
                            let mut guard = store.lock().unwrap();
                            let removed = guard.delete(id);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            removed
                        };
                        on_changed();
                        Ok(json!({ "deleted": removed.is_some() }))
                    })
                }),
            );
        }
    }
}
