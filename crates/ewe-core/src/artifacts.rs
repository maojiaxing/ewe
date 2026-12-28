//! Chat 模式独立 Artifact 领域存储与 RPC 模块（§4.2 & Phase 4）。
//!
//! 架构约束：
//! - 独立持久化在 `<data_dir>/artifacts/<conv_id>/<artifact_id>.json`，绝不塞入 `conversations.json` 与 `v1.agent.changed` 全量广播；
//! - 前端通过 `v1.artifacts.list` / `v1.artifacts.get` 按需拉取；
//! - 写入 Artifact 时自动为对应会话打上 `capability_tags: ["has:artifacts"]`，驱动右侧 Artifact 面板按需滑出；
//! - 可执行 HTML / SVG / 交互原型由无宿主桥接、断网的隔离沙箱渲染，绝不进入主 QuickJS VM。

use crate::{
    agent::AgentManager,
    copy_store::write_atomic,
    host::{HostModule, HostRegistry, host_methods},
    snapshot::LiveSnapshotStore,
    validate_safe_id,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_ARTIFACT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Markdown,
    Html,
    Svg,
    Mermaid,
    Table,
    Code,
}

impl ArtifactKind {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "html" => Self::Html,
            "svg" => Self::Svg,
            "mermaid" => Self::Mermaid,
            "table" => Self::Table,
            "code" => Self::Code,
            _ => Self::Markdown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactRecord {
    pub id: String,
    pub conversation_id: String,
    pub title: String,
    pub kind: ArtifactKind,
    pub version: u32,
    pub content: String,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactSummary {
    pub id: String,
    pub conversation_id: String,
    pub title: String,
    pub kind: ArtifactKind,
    pub version: u32,
    pub created_at: u64,
    pub updated_at: u64,
}

impl From<&ArtifactRecord> for ArtifactSummary {
    fn from(r: &ArtifactRecord) -> Self {
        Self {
            id: r.id.clone(),
            conversation_id: r.conversation_id.clone(),
            title: r.title.clone(),
            kind: r.kind,
            version: r.version,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1)
}

#[derive(Debug, Clone)]
pub struct ArtifactStore {
    root: PathBuf,
}

impl ArtifactStore {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            root: data_dir.as_ref().join("artifacts"),
        }
    }

    fn conv_dir(&self, conversation_id: &str) -> Result<PathBuf> {
        validate_safe_id("conversationId", conversation_id)?;
        Ok(self.root.join(conversation_id))
    }

    fn artifact_path(&self, conversation_id: &str, artifact_id: &str) -> Result<PathBuf> {
        validate_safe_id("artifactId", artifact_id)?;
        Ok(self.conv_dir(conversation_id)?.join(format!("{artifact_id}.json")))
    }

    pub fn upsert(
        &self,
        conversation_id: &str,
        artifact_id: Option<&str>,
        title: &str,
        kind: ArtifactKind,
        content: &str,
    ) -> Result<ArtifactRecord> {
        ensure!(content.len() <= MAX_ARTIFACT_BYTES, "Artifact 内容超过 2 MiB 上限");
        let id = match artifact_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(existing) => {
                validate_safe_id("artifactId", existing)?;
                existing.to_string()
            }
            None => format!("art-{}", now_ms()),
        };
        let path = self.artifact_path(conversation_id, &id)?;
        let prev = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<ArtifactRecord>(&raw).ok());
        let ts = now_ms();
        let rec = ArtifactRecord {
            id,
            conversation_id: conversation_id.to_string(),
            title: if title.trim().is_empty() {
                "Untitled Artifact".to_string()
            } else {
                title.trim().to_string()
            },
            kind,
            version: prev.as_ref().map(|p| p.version.saturating_add(1)).unwrap_or(1),
            content: content.to_string(),
            created_at: prev.as_ref().map(|p| p.created_at).unwrap_or(ts),
            updated_at: ts,
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_atomic(&path, &serde_json::to_vec_pretty(&rec)?)?;
        Ok(rec)
    }

    pub fn get(&self, conversation_id: &str, artifact_id: &str) -> Result<Option<ArtifactRecord>> {
        let path = self.artifact_path(conversation_id, artifact_id)?;
        let Ok(raw) = fs::read_to_string(&path) else {
            return Ok(None);
        };
        let rec = serde_json::from_str::<ArtifactRecord>(&raw)
            .with_context(|| format!("解析 Artifact 失败: {}", path.display()))?;
        Ok(Some(rec))
    }

    pub fn list(&self, conversation_id: Option<&str>) -> Result<Vec<ArtifactSummary>> {
        let mut items = Vec::new();
        let dirs: Vec<PathBuf> = if let Some(cid) = conversation_id.map(str::trim).filter(|s| !s.is_empty()) {
            vec![self.conv_dir(cid)?]
        } else if self.root.is_dir() {
            fs::read_dir(&self.root)?
                .filter_map(|e| e.ok().map(|x| x.path()))
                .filter(|p| p.is_dir())
                .collect()
        } else {
            Vec::new()
        };

        for dir in dirs {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(raw) = fs::read_to_string(&path)
                    && let Ok(rec) = serde_json::from_str::<ArtifactRecord>(&raw)
                {
                    items.push(ArtifactSummary::from(&rec));
                }
            }
        }
        items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| b.id.cmp(&a.id)));
        Ok(items)
    }

    pub fn delete(&self, conversation_id: &str, artifact_id: &str) -> Result<bool> {
        let path = self.artifact_path(conversation_id, artifact_id)?;
        if path.is_file() {
            fs::remove_file(&path)?;
            return Ok(true);
        }
        Ok(false)
    }
}

pub struct ArtifactModule {
    store: Arc<ArtifactStore>,
    agents: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
}

impl ArtifactModule {
    pub fn new(
        data_dir: impl AsRef<Path>,
        agents: Arc<Mutex<AgentManager>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            store: Arc::new(ArtifactStore::new(data_dir)),
            agents,
            snapshots,
            on_changed,
        }
    }
}

impl HostModule for ArtifactModule {
    fn name(&self) -> &'static str {
        "artifacts"
    }

    fn register(&self, reg: &mut HostRegistry) {
        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::ARTIFACTS_LIST,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    Box::pin(async move {
                        let conv_id = payload["conversationId"].as_str();
                        let items = store.list(conv_id)?;
                        Ok(json!({ "items": items }))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::ARTIFACTS_GET,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    Box::pin(async move {
                        let conv_id = payload["conversationId"]
                            .as_str()
                            .context("缺少 conversationId")?;
                        let art_id = payload["artifactId"]
                            .as_str()
                            .or_else(|| payload["id"].as_str())
                            .context("缺少 artifactId")?;
                        let rec = store
                            .get(conv_id, art_id)?
                            .context("Artifact 不存在")?;
                        Ok(json!(rec))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            let agents = Arc::clone(&self.agents);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::ARTIFACTS_UPSERT,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let agents = Arc::clone(&agents);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conv_id = payload["conversationId"]
                            .as_str()
                            .context("缺少 conversationId")?;
                        let art_id = payload["artifactId"]
                            .as_str()
                            .or_else(|| payload["id"].as_str());
                        let title = payload["title"].as_str().unwrap_or("Untitled Artifact");
                        let kind = ArtifactKind::parse(
                            payload["kind"].as_str().unwrap_or("markdown"),
                        );
                        let content = payload["content"].as_str().unwrap_or("");
                        let rec = store.upsert(conv_id, art_id, title, kind, content)?;
                        // 自动为所属会话标注 has:artifacts，触发右侧 Artifact 面板按需滑出
                        {
                            let mut guard = agents.lock().unwrap();
                            let conv = guard.get_or_create(conv_id);
                            if !conv.capability_tags.iter().any(|t| t == "has:artifacts") {
                                conv.capability_tags.push("has:artifacts".to_string());
                            }
                            guard.save_to_disk();
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                        }
                        on_changed();
                        Ok(json!(rec))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::ARTIFACTS_DELETE,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    Box::pin(async move {
                        let conv_id = payload["conversationId"]
                            .as_str()
                            .context("缺少 conversationId")?;
                        let art_id = payload["artifactId"]
                            .as_str()
                            .or_else(|| payload["id"].as_str())
                            .context("缺少 artifactId")?;
                        let deleted = store.delete(conv_id, art_id)?;
                        Ok(json!({ "ok": true, "deleted": deleted }))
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
    fn artifact_store_persists_separately_bumps_versions_and_blocks_traversal() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-artifacts-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let store = ArtifactStore::new(&dir);
        let v1 = store
            .upsert(
                "conv-chat-1",
                Some("doc-plan"),
                "Architecture Plan",
                ArtifactKind::Markdown,
                "# V1\nHello",
            )
            .unwrap();
        assert_eq!(v1.version, 1);

        let v2 = store
            .upsert(
                "conv-chat-1",
                Some("doc-plan"),
                "Architecture Plan",
                ArtifactKind::Html,
                "<h1>V2</h1>",
            )
            .unwrap();
        assert_eq!(v2.version, 2);
        assert_eq!(v2.kind, ArtifactKind::Html);

        // Path traversal rejected
        assert!(store.upsert("../escape", Some("a"), "bad", ArtifactKind::Code, "x").is_err());
        assert!(store.get("conv-chat-1", "../escape").is_err());

        // Cross-conversation library listing works
        let all = store.list(None).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "doc-plan");

        let loaded = store.get("conv-chat-1", "doc-plan").unwrap().unwrap();
        assert_eq!(loaded.content, "<h1>V2</h1>");
        assert!(store.delete("conv-chat-1", "doc-plan").unwrap());
        assert!(store.list(Some("conv-chat-1")).unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
