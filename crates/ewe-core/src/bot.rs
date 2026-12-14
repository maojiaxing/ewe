//! `Bot` 领域模型（类似 `@tag` 角色化 Agent：人设、系统提示词、工具权限与模型配置）。
//!
//! 权威模型与 `v1.bots.*` 能力归属 `ewe-core`，支持在 Chatbox 中通过 `@tag` 解析调用；
//! 具体远端持久化与同步由 `ewe-bridges` 负责。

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
pub struct Bot {
    pub id: String,
    /// 可在 Chatbox 中 `@tag` 提及的短句柄（如 `reviewer`、`coder`）
    pub tag: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub metadata: Value,
}

#[derive(Debug, Default)]
pub struct BotStore {
    items: BTreeMap<String, Bot>,
}

impl BotStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn list(&self) -> Vec<Bot> {
        self.items.values().cloned().collect()
    }

    pub fn get(&self, id: &str) -> Option<Bot> {
        self.items.get(id).cloned()
    }

    /// 按 `@tag`（兼容带或不带 `@` 前缀，忽略大小写）查找 Bot。
    pub fn resolve_tag(&self, raw_tag: &str) -> Option<Bot> {
        let needle = raw_tag.trim().trim_start_matches('@').to_lowercase();
        self.items
            .values()
            .find(|b| b.tag.trim_start_matches('@').eq_ignore_ascii_case(&needle))
            .cloned()
    }

    pub fn upsert(&mut self, mut bot: Bot) -> Bot {
        bot.tag = bot.tag.trim().trim_start_matches('@').to_string();
        self.items.insert(bot.id.clone(), bot.clone());
        bot
    }

    pub fn delete(&mut self, id: &str) -> Option<Bot> {
        self.items.remove(id)
    }

    pub fn sync_snapshot(&self, snapshots: &mut LiveSnapshotStore) {
        snapshots.publish(topics::BOTS, json!(self.list()));
    }
}

pub struct BotModule {
    store: Arc<Mutex<BotStore>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
}

impl BotModule {
    pub fn new(
        store: Arc<Mutex<BotStore>>,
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

impl HostModule for BotModule {
    fn name(&self) -> &'static str {
        "bots"
    }

    fn register(&self, reg: &mut HostRegistry) {
        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::BOTS_LIST,
                Arc::new(move |_| {
                    let store = Arc::clone(&store);
                    Box::pin(async move { Ok(json!(store.lock().unwrap().list())) })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::BOTS_GET,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    Box::pin(async move {
                        let id = payload["id"].as_str().context("缺少 payload.id")?;
                        let bot = store
                            .lock()
                            .unwrap()
                            .get(id)
                            .with_context(|| format!("Bot 不存在: {id}"))?;
                        Ok(json!(bot))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::BOTS_RESOLVE_TAG,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    Box::pin(async move {
                        let tag = payload["tag"].as_str().context("缺少 payload.tag")?;
                        let bot = store.lock().unwrap().resolve_tag(tag);
                        Ok(json!(bot))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::BOTS_UPSERT,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let bot: Bot =
                            serde_json::from_value(payload).context("解析 Bot 定义失败")?;
                        let saved = {
                            let mut guard = store.lock().unwrap();
                            let saved = guard.upsert(bot);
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
                host_methods::BOTS_DELETE,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_bot_by_tag_case_insensitively() {
        let mut store = BotStore::new();
        store.upsert(Bot {
            id: "b1".into(),
            tag: "@Reviewer".into(),
            name: "Code Reviewer".into(),
            description: String::new(),
            system_prompt: "Review PRs".into(),
            model: None,
            tools: vec![],
            metadata: Value::Null,
        });

        let found = store.resolve_tag("@reviewer").unwrap();
        assert_eq!(found.id, "b1");
        assert_eq!(found.tag, "Reviewer");
        assert!(store.resolve_tag("reviewer").is_some());
    }
}
