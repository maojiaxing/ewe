//! `Bot` 领域模型（类似 `@tag` 角色化 Agent：人设、系统提示词、工具权限与模型配置）。
//!
//! 权威模型与 `v1.bots.*` 能力归属 `ewe-core`，支持在 Conversation 中通过 `@tag` 解析调用；
//! 具体远端持久化与同步由 `ewe-bridges` 负责。

use crate::{
    host::{HostModule, HostRegistry, host_methods},
    snapshot::{LiveSnapshotStore, topics},
};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

const BUILTIN_EWE_BOT_MD: &str = include_str!("../../../.agents/bots/ewe.md");
const BUILTIN_COORDINATOR_BOT_MD: &str = include_str!("../../../.agents/bots/coordinator.md");

/// 判断 Bot 元数据是否显式声明允许向下派发子代理（例如 `@ewe`、`@coordinator`）。
pub fn bot_can_spawn_subagents(bot: &Bot) -> bool {
    bot.metadata
        .get("canSpawnSubagents")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bot {
    pub id: String,
    /// 可在 Conversation 中 `@tag` 提及的短句柄（如 `reviewer`、`coder`）
    pub tag: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<String>,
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
        // 同名 tag 覆盖旧记录，确保本地/工作区定义覆盖内置定义且列表中无重复 tag
        let stale_ids: Vec<String> = self
            .items
            .iter()
            .filter(|(id, existing)| {
                id.as_str() != bot.id.as_str()
                    && !bot.tag.is_empty()
                    && existing
                        .tag
                        .trim_start_matches('@')
                        .eq_ignore_ascii_case(&bot.tag)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for stale_id in stale_ids {
            self.items.remove(&stale_id);
        }
        self.items.insert(bot.id.clone(), bot.clone());
        bot
    }

    pub fn delete(&mut self, id: &str) -> Option<Bot> {
        self.items.remove(id)
    }

    /// 移除指定来源（如 `"workspace"`）加载的全部 Bot（供撤销项目信任时立即卸载）。
    pub fn remove_by_source(&mut self, source: &str) -> usize {
        let stale: Vec<String> = self
            .items
            .iter()
            .filter(|(_, b)| b.metadata.get("source").and_then(Value::as_str) == Some(source))
            .map(|(id, _)| id.clone())
            .collect();
        let count = stale.len();
        for id in stale {
            self.items.remove(&id);
        }
        count
    }

    /// 加载编译期内嵌的默认 `@ewe` Bot。
    pub fn load_builtin_ewe(&mut self) -> anyhow::Result<Bot> {
        let bot = parse_bot_markdown("ewe", BUILTIN_EWE_BOT_MD, "builtin")?;
        Ok(self.upsert(bot))
    }

    /// 加载编译期内嵌的默认 `@coordinator` Bot（面向任意项目的单任务协调者）。
    pub fn load_builtin_coordinator(&mut self) -> anyhow::Result<Bot> {
        let bot = parse_bot_markdown("coordinator", BUILTIN_COORDINATOR_BOT_MD, "builtin")?;
        Ok(self.upsert(bot))
    }

    /// 从单个 Markdown 文件加载 Bot 定义（支持 YAML frontmatter + 正文系统提示词）。
    pub fn load_markdown_file(&mut self, path: &Path, source: &str) -> anyhow::Result<Bot> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("读取 Bot 定义文件失败: {}", path.display()))?;
        let fallback_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("bot");
        let mut bot = parse_bot_markdown(fallback_name, &content, source)?;
        if let Value::Object(ref mut obj) = bot.metadata {
            obj.insert("path".to_string(), json!(path.display().to_string()));
        }
        Ok(self.upsert(bot))
    }

    /// 扫描目录中的 `*.md` 文件加载 Bot 定义；目录不存在时静默忽略，单文件格式错误记警告后跳过。
    pub fn load_dir(&mut self, dir: &Path, source: &str) -> usize {
        let Ok(entries) = fs::read_dir(dir) else {
            return 0;
        };
        let mut paths: Vec<_> = entries
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            })
            .collect();
        paths.sort();

        let mut loaded = 0usize;
        for path in paths {
            match self.load_markdown_file(&path, source) {
                Ok(_) => loaded += 1,
                Err(err) => {
                    log::warn!("[bots] 跳过无效 Bot 定义 {}: {err}", path.display());
                }
            }
        }
        loaded
    }

    pub fn sync_snapshot(&self, snapshots: &mut LiveSnapshotStore) {
        snapshots.publish(topics::BOTS, json!(self.list()));
    }
}

/// 解析带可选 YAML frontmatter 的 Bot Markdown 定义。
pub fn parse_bot_markdown(fallback_name: &str, raw: &str, source: &str) -> anyhow::Result<Bot> {
    let normalized = raw.replace("\r\n", "\n");
    let (frontmatter, body) = split_frontmatter(&normalized);
    let fields = parse_simple_yaml_frontmatter(frontmatter);

    let fallback = fallback_name.trim().trim_start_matches('@');
    let name = fields
        .scalars
        .get("name")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string();
    let tag = fields
        .scalars
        .get("tag")
        .map(String::as_str)
        .unwrap_or(&name)
        .trim()
        .trim_start_matches('@')
        .to_string();
    anyhow::ensure!(!tag.is_empty(), "Bot 定义缺少有效的 name 或 tag");

    let id = fields
        .scalars
        .get("id")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("bot-{}", tag.to_ascii_lowercase()));
    let description = fields
        .scalars
        .get("description")
        .cloned()
        .unwrap_or_default();
    let model = fields
        .scalars
        .get("model")
        .cloned()
        .filter(|s| !s.is_empty());
    let model_family = fields
        .scalars
        .get("model_family")
        .or_else(|| fields.scalars.get("family"))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let tools = fields.lists.get("tools").cloned().unwrap_or_default();

    let mut metadata = Map::new();
    metadata.insert("source".to_string(), json!(source));
    if let Some(disallowed) = fields.lists.get("disallowedTools")
        && !disallowed.is_empty()
    {
        metadata.insert("disallowedTools".to_string(), json!(disallowed));
    }
    if let Some(skills) = fields.lists.get("skills")
        && !skills.is_empty()
    {
        metadata.insert("skills".to_string(), json!(skills));
    }
    if let Some(effort) = fields
        .scalars
        .get("effort")
        .or_else(|| fields.scalars.get("thinking"))
    {
        metadata.insert("effort".to_string(), json!(effort));
    }
    if let Some(raw_spawn) = fields.scalars.get("canSpawnSubagents") {
        if raw_spawn.eq_ignore_ascii_case("true") {
            metadata.insert("canSpawnSubagents".to_string(), json!(true));
        } else if raw_spawn.eq_ignore_ascii_case("false") {
            metadata.insert("canSpawnSubagents".to_string(), json!(false));
        }
    }

    Ok(Bot {
        id,
        tag,
        name,
        description,
        system_prompt: body.trim().to_string(),
        model,
        model_family,
        tools,
        metadata: Value::Object(metadata),
    })
}

fn split_frontmatter(input: &str) -> (&str, &str) {
    let Some(rest) = input.strip_prefix("---\n") else {
        return ("", input);
    };
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        if line.trim() == "---" {
            let fm = &rest[..offset];
            let body = &rest[offset + line.len()..];
            return (fm, body);
        }
        offset += line.len();
    }
    ("", input)
}

#[derive(Default)]
struct FrontmatterFields {
    scalars: BTreeMap<String, String>,
    lists: BTreeMap<String, Vec<String>>,
}

fn unquote_yaml(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].to_string();
    }
    trimmed.to_string()
}

fn parse_inline_list(raw: &str) -> Vec<String> {
    let inner = raw.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split(',')
        .map(unquote_yaml)
        .filter(|s| !s.is_empty())
        .collect()
}

/// 轻量 YAML frontmatter 解析：支持标量 `key: value`、行内列表 `[a, b]` 与多行 `- item`。
fn parse_simple_yaml_frontmatter(frontmatter: &str) -> FrontmatterFields {
    let mut out = FrontmatterFields::default();
    let mut active_list_key: Option<String> = None;

    for raw_line in frontmatter.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(ref key) = active_list_key {
                let val = unquote_yaml(item);
                if !val.is_empty() {
                    out.lists.entry(key.clone()).or_default().push(val);
                }
            }
            continue;
        }
        active_list_key = None;
        let Some((k, v)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k.trim().to_string();
        let val = v.trim();
        if val.is_empty() {
            active_list_key = Some(key);
        } else if val.starts_with('[') && val.ends_with(']') {
            out.lists.insert(key, parse_inline_list(val));
        } else {
            out.scalars.insert(key, unquote_yaml(val));
        }
    }
    out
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
            model_family: Some("review".into()),
            tools: vec![],
            metadata: Value::Null,
        });

        let found = store.resolve_tag("@reviewer").unwrap();
        assert_eq!(found.id, "b1");
        assert_eq!(found.tag, "Reviewer");
        assert!(store.resolve_tag("reviewer").is_some());
    }

    #[test]
    fn loads_builtin_ewe_bot_with_readonly_metadata() {
        let mut store = BotStore::new();
        let ewe = store.load_builtin_ewe().unwrap();
        assert_eq!(ewe.tag, "ewe");
        assert_eq!(ewe.name, "ewe");
        assert!(ewe.system_prompt.contains("@ewe"));
        assert_eq!(ewe.metadata["disallowedTools"], json!(["write", "edit"]));
        assert_eq!(ewe.metadata["canSpawnSubagents"], json!(true));
        assert!(bot_can_spawn_subagents(&ewe));
        assert_eq!(ewe.metadata["source"], json!("builtin"));
        assert_eq!(ewe.model_family.as_deref(), Some("default"));
        assert!(store.resolve_tag("@ewe").is_some());
    }

    #[test]
    fn loads_builtin_coordinator_bot_with_orchestration_metadata() {
        let mut store = BotStore::new();
        let coord = store.load_builtin_coordinator().unwrap();
        assert_eq!(coord.tag, "coordinator");
        assert_eq!(coord.name, "coordinator");
        assert!(coord.system_prompt.contains("@coordinator"));
        assert_eq!(coord.metadata["disallowedTools"], json!(["write", "edit"]));
        assert_eq!(coord.metadata["canSpawnSubagents"], json!(true));
        assert!(bot_can_spawn_subagents(&coord));
        assert!(!coord.system_prompt.contains("自己直接改"));
        assert!(!coord.system_prompt.contains("自己收口修复"));
        assert_eq!(coord.metadata["source"], json!("builtin"));
        assert_eq!(coord.model_family.as_deref(), Some("coordinator"));
        assert!(store.resolve_tag("@coordinator").is_some());
    }

    #[test]
    fn dir_bot_overrides_builtin_by_tag_and_skips_invalid_files() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-bots-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("ewe.md"),
            "---\nname: Custom Ewe\ntag: ewe\ndescription: workspace override\ntools: [read, bash]\n---\nOverride prompt",
        )
        .unwrap();
        fs::write(dir.join("helper.md"), "Just a prompt body").unwrap();
        fs::write(dir.join("notes.txt"), "ignored").unwrap();

        let mut store = BotStore::new();
        store.load_builtin_ewe().unwrap();
        let count = store.load_dir(&dir, "workspace");
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(count, 2);
        assert_eq!(store.list().len(), 2);
        let ewe = store.resolve_tag("ewe").unwrap();
        assert_eq!(ewe.name, "Custom Ewe");
        assert_eq!(ewe.description, "workspace override");
        assert_eq!(ewe.tools, vec!["read", "bash"]);
        assert_eq!(ewe.system_prompt, "Override prompt");
        assert_eq!(ewe.metadata["source"], json!("workspace"));

        let helper = store.resolve_tag("helper").unwrap();
        assert_eq!(helper.system_prompt, "Just a prompt body");
    }
}
