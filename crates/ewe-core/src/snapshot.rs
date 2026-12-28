//! 按需精准脏检测（参考 herdr-app `Snapshot + REVISIONS + LiveReads`）：
//! - 每个状态主题维护独立 JSON 值与单调递增版本号；
//! - 仅当 `publish` 的新值与旧值不同才递增版本号；
//! - Mod 副本读取某个主题时自动记入该副本的 `LiveReads`；
//! - 刷新前只检查该副本真正读过的主题是否升版本，避免无关面板跟着重绘。

use crate::copy_store::CopyId;
use serde_json::Value;
use std::collections::HashMap;

pub mod topics {
    // 壳层 UI 主题
    pub const LAYOUT: &str = "layout";
    pub const LAYOUT_OPTIONS: &str = "layout_options";
    pub const THEME: &str = "theme";
    pub const SETTINGS: &str = "settings";
    pub const KEYS: &str = "keys";
    pub const FOCUSED: &str = "focused";
    pub const FRAME: &str = "frame";
    pub const WORKSPACE_MODE: &str = "workspace_mode";
    pub const WORKSPACE_PANELS: &str = "workspace_panels";
    pub const WINDOW_CHROME: &str = "window_chrome";

    // 核心业务领域主题（后端无关，由任意 Bridge 投影写入）
    pub const PROJECTS: &str = "domain.projects";
    pub const BOTS: &str = "domain.bots";
    pub const TERMINALS: &str = "domain.terminals";
    pub const AGENTS: &str = "domain.agents";
    pub const AGENT_PROFILES: &str = "domain.agent_profiles";
    pub const CONNECTION: &str = "domain.connection";
    pub const TASKS: &str = "domain.tasks";
    pub const MEMORY: &str = "domain.memory";
    pub const MODEL_FAMILIES: &str = "domain.model_families";
    pub const COMMANDS: &str = "domain.commands";
    pub const SKILLS: &str = "domain.skills";
}

#[derive(Debug, Default)]
pub struct LiveSnapshotStore {
    values: HashMap<String, Value>,
    revisions: HashMap<String, u64>,
    live_reads: HashMap<CopyId, HashMap<String, u64>>,
}

impl LiveSnapshotStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 发布某个主题的新快照；仅在 JSON 值真正变化时递增版本号并返回 `true`。
    pub fn publish(&mut self, topic: impl Into<String>, value: Value) -> bool {
        let key = topic.into();
        if self.values.get(&key) == Some(&value) {
            return false;
        }
        self.values.insert(key.clone(), value);
        let rev = self.revisions.entry(key).or_insert(0);
        *rev += 1;
        true
    }

    /// Mod 副本读取主题快照，并把当前版本号登记到该副本的 `LiveReads` 中。
    pub fn read(&mut self, copy_id: CopyId, topic: &str) -> Value {
        let current_rev = self.revisions.get(topic).copied().unwrap_or(0);
        self.live_reads
            .entry(copy_id)
            .or_default()
            .insert(topic.to_string(), current_rev);
        self.values.get(topic).cloned().unwrap_or(Value::Null)
    }

    /// 只读获取某主题当前快照（不登记 `LiveReads`，供宿主推送状态时使用）。
    pub fn get(&self, topic: &str) -> Option<Value> {
        self.values.get(topic).cloned()
    }

    /// 获取某主题当前版本号（仅用于观测/调试）。
    pub fn revision(&self, topic: &str) -> u64 {
        self.revisions.get(topic).copied().unwrap_or(0)
    }

    /// 返回该副本读过的主题中，版本号已领先于上次读取的变更列表。
    pub fn changed_topics(&self, copy_id: CopyId) -> Vec<String> {
        let Some(reads) = self.live_reads.get(&copy_id) else {
            return Vec::new();
        };
        let mut dirty: Vec<String> = reads
            .iter()
            .filter_map(|(topic, seen_rev)| {
                let current_rev = self.revisions.get(topic).copied().unwrap_or(0);
                (current_rev != *seen_rev).then(|| topic.clone())
            })
            .collect();
        dirty.sort();
        dirty
    }

    /// 判断某个副本是否需要重绘。
    pub fn snapshot_changed(&self, copy_id: CopyId) -> bool {
        let Some(reads) = self.live_reads.get(&copy_id) else {
            return false;
        };
        reads
            .iter()
            .any(|(topic, seen_rev)| self.revisions.get(topic).copied().unwrap_or(0) != *seen_rev)
    }

    /// 副本已同步最新脏主题后，将已推送主题的版本号推进到当前版本。
    pub fn ack_topics(&mut self, copy_id: CopyId, synced_topics: &[String]) {
        if let Some(reads) = self.live_reads.get_mut(&copy_id) {
            for topic in synced_topics {
                let current_rev = self.revisions.get(topic).copied().unwrap_or(0);
                reads.insert(topic.clone(), current_rev);
            }
        }
    }

    /// 卸载 Mod 副本时清理其 `LiveReads` 记录。
    pub fn drop_copy(&mut self, copy_id: CopyId) {
        self.live_reads.remove(&copy_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_dirty_readers_are_notified() {
        let mut store = LiveSnapshotStore::new();
        let files_copy = CopyId(1);
        let term_copy = CopyId(2);

        assert!(store.publish(topics::FOCUSED, json!("pane-a")));
        assert!(!store.publish(topics::FOCUSED, json!("pane-a"))); // 值未变不升版本
        assert!(store.publish(topics::TERMINALS, json!(["t1"])));

        let _ = store.read(files_copy, topics::FOCUSED);
        let _ = store.read(term_copy, topics::TERMINALS);

        assert!(store.publish(topics::TERMINALS, json!(["t1", "t2"])));
        assert!(!store.snapshot_changed(files_copy));
        assert!(store.snapshot_changed(term_copy));
        assert_eq!(
            store.changed_topics(term_copy),
            vec![topics::TERMINALS.to_string()]
        );
    }
}
