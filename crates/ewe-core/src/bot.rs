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
const BUILTIN_LONEWOLF_BOT_MD: &str = include_str!("../../../.agents/bots/lonewolf.md");

/// 判断 Bot 元数据是否显式声明允许向下派发子代理（例如 `@ewe`、`@coordinator`）。
pub fn bot_can_spawn_subagents(bot: &Bot) -> bool {
    bot.metadata
        .get("canSpawnSubagents")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// 判断 Bot 是否运行在独狼模式（`@lonewolf` 或在 frontmatter 中声明 `execution_mode: lonewolf`）。
pub fn bot_is_lonewolf(bot: &Bot) -> bool {
    if bot
        .metadata
        .get("executionMode")
        .and_then(Value::as_str)
        .and_then(crate::agent::AgentExecutionMode::parse)
        .is_some_and(crate::agent::AgentExecutionMode::is_lonewolf)
    {
        return true;
    }
    bot.tag.trim_start_matches('@').eq_ignore_ascii_case("lonewolf")
}

/// 提取 Bot frontmatter 中可选声明的 `handoff_policy` 覆写配置。
pub fn bot_handoff_policy(bot: &Bot) -> Option<crate::agent::LoneWolfPolicy> {
    bot.metadata
        .get("handoffPolicy")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value::<crate::agent::LoneWolfPolicy>(v.clone()).ok())
        .map(crate::agent::LoneWolfPolicy::sanitized)
}

/// Bot frontmatter 中 `workspace_side.panels` 的单个面板声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotWorkspaceSidePanel {
    #[serde(rename = "mod")]
    pub mod_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub props: Value,
}

/// Bot frontmatter 中的 `workspace_side` 侧栏工作面配方（优先级高于 `main.json` 的 `profiles`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotWorkspaceSideSpec {
    #[serde(default, alias = "defaultOpen")]
    pub default_open: bool,
    #[serde(
        default,
        alias = "defaultPanel",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_panel: Option<String>,
    #[serde(default)]
    pub panels: Vec<BotWorkspaceSidePanel>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_side: Option<BotWorkspaceSideSpec>,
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

    /// 加载编译期内嵌的默认 `@lonewolf` Bot（与 `@coordinator` 平级的独狼全栈执行者）。
    pub fn load_builtin_lonewolf(&mut self) -> anyhow::Result<Bot> {
        let bot = parse_bot_markdown("lonewolf", BUILTIN_LONEWOLF_BOT_MD, "builtin")?;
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

/// 解析带可选 YAML frontmatter 的 Bot Markdown 定义（支持完整嵌套 YAML，如 `workspace_side`）。
pub fn parse_bot_markdown(fallback_name: &str, raw: &str, source: &str) -> anyhow::Result<Bot> {
    let normalized = raw.replace("\r\n", "\n");
    let (frontmatter, body) = split_frontmatter(&normalized);
    let fm_value: Value = if frontmatter.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_saphyr::from_str::<Value>(frontmatter)
            .with_context(|| format!("解析 Bot `{fallback_name}` YAML frontmatter 失败"))?
    };
    let fm_map = fm_value.as_object();
    let get_str = |key: &str| -> Option<String> {
        fm_map
            .and_then(|m| m.get(key))
            .and_then(|v| match v {
                Value::String(s) => Some(s.trim().to_string()),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
    };
    let get_str_list = |key: &str| -> Vec<String> {
        fm_map
            .and_then(|m| m.get(key))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };

    let fallback = fallback_name.trim().trim_start_matches('@');
    let name = get_str("name").unwrap_or_else(|| fallback.to_string());
    let tag = get_str("tag")
        .unwrap_or_else(|| name.clone())
        .trim()
        .trim_start_matches('@')
        .to_string();
    anyhow::ensure!(!tag.is_empty(), "Bot 定义缺少有效的 name 或 tag");

    let id = get_str("id").unwrap_or_else(|| format!("bot-{}", tag.to_ascii_lowercase()));
    let description = get_str("description").unwrap_or_default();
    let model = get_str("model");
    let model_family = get_str("model_family")
        .or_else(|| get_str("family"))
        .map(|s| s.to_ascii_lowercase());
    let thread_type = get_str("thread_type").or_else(|| get_str("threadType"));
    let workspace_side = fm_map
        .and_then(|m| m.get("workspace_side").or_else(|| m.get("workspaceSide")))
        .filter(|v| !v.is_null())
        .map(|v| serde_json::from_value::<BotWorkspaceSideSpec>(v.clone()))
        .transpose()
        .with_context(|| format!("解析 Bot `{fallback_name}` 的 workspace_side 失败"))?;
    let tools = get_str_list("tools");

    let mut metadata = Map::new();
    metadata.insert("source".to_string(), json!(source));
    let disallowed = get_str_list("disallowedTools");
    if !disallowed.is_empty() {
        metadata.insert("disallowedTools".to_string(), json!(disallowed));
    }
    let skills = get_str_list("skills");
    if !skills.is_empty() {
        metadata.insert("skills".to_string(), json!(skills));
    }
    if let Some(effort) = get_str("effort").or_else(|| get_str("thinking")) {
        metadata.insert("effort".to_string(), json!(effort));
    }
    if let Some(raw_spawn) = fm_map.and_then(|m| m.get("canSpawnSubagents")) {
        if let Some(b) = raw_spawn.as_bool() {
            metadata.insert("canSpawnSubagents".to_string(), json!(b));
        } else if let Some(s) = raw_spawn.as_str() {
            if s.eq_ignore_ascii_case("true") {
                metadata.insert("canSpawnSubagents".to_string(), json!(true));
            } else if s.eq_ignore_ascii_case("false") {
                metadata.insert("canSpawnSubagents".to_string(), json!(false));
            }
        }
    }
    if let Some(raw_mode) = get_str("execution_mode").or_else(|| get_str("executionMode"))
        && let Some(parsed) = crate::agent::AgentExecutionMode::parse(&raw_mode)
    {
        metadata.insert(
            "executionMode".to_string(),
            json!(if parsed.is_lonewolf() { "lonewolf" } else { "standard" }),
        );
    }
    if let Some(raw_policy) = fm_map
        .and_then(|m| m.get("handoff_policy").or_else(|| m.get("handoffPolicy")))
        .filter(|v| !v.is_null())
    {
        let parsed = serde_json::from_value::<crate::agent::LoneWolfPolicy>(raw_policy.clone())
            .with_context(|| format!("解析 Bot `{fallback_name}` 的 handoff_policy 失败"))?
            .sanitized();
        metadata.insert("handoffPolicy".to_string(), json!(parsed));
    }

    Ok(Bot {
        id,
        tag,
        name,
        description,
        system_prompt: body.trim().to_string(),
        model,
        model_family,
        thread_type,
        workspace_side,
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
            thread_type: None,
            workspace_side: None,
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
        assert_eq!(
            ewe.metadata["disallowedTools"],
            json!(["write", "edit", "subagent"])
        );
        assert_eq!(ewe.metadata["canSpawnSubagents"], json!(true));
        assert!(bot_can_spawn_subagents(&ewe));
        assert_eq!(ewe.metadata["source"], json!("builtin"));
        assert_eq!(ewe.model_family.as_deref(), Some("ewe"));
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
    fn loads_builtin_lonewolf_bot_peer_with_coordinator_and_parses_custom_policy() {
        let mut store = BotStore::new();
        let coord = store.load_builtin_coordinator().unwrap();
        let lw = store.load_builtin_lonewolf().unwrap();
        assert_eq!(coord.tag, "coordinator");
        assert_eq!(lw.tag, "lonewolf");
        assert_eq!(lw.thread_type.as_deref(), Some("lonewolf"));
        assert_eq!(lw.model_family.as_deref(), Some("coordinator"));
        assert_eq!(lw.metadata["disallowedTools"], json!(["subagent"]));
        assert_eq!(lw.metadata["canSpawnSubagents"], json!(false));
        assert!(!bot_can_spawn_subagents(&lw));
        assert!(bot_is_lonewolf(&lw));
        assert!(!bot_is_lonewolf(&coord));
        assert!(store.resolve_tag("@lonewolf").is_some());

        let custom_raw = r#"---
name: deep-solo
tag: deep-solo
execution_mode: lonewolf
handoff_policy:
  max_context_tokens: 150000
  max_turns_per_epoch: 30
---
Custom solo agent.
"#;
        let custom = parse_bot_markdown("deep-solo", custom_raw, "workspace").unwrap();
        assert!(bot_is_lonewolf(&custom));
        let pol = bot_handoff_policy(&custom).expect("custom handoff policy");
        assert_eq!(pol.max_context_tokens, 150_000);
        assert_eq!(pol.max_turns_per_epoch, 30);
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

    #[test]
    fn parses_nested_workspace_side_and_thread_type_from_yaml_frontmatter() {
        let raw = r#"---
name: analyst
tag: analyst
thread_type: analyst
workspace_side:
  default_open: true
  default_panel: sql-charts
  panels:
    - mod: sql-charts
    - mod: subagent-pane
      when: hasSubagents
---
You are a SQL analyst.
"#;
        let bot = parse_bot_markdown("analyst", raw, "workspace").unwrap();
        assert_eq!(bot.thread_type.as_deref(), Some("analyst"));
        let ws = bot.workspace_side.expect("workspace_side parsed");
        assert!(ws.default_open);
        assert_eq!(ws.default_panel.as_deref(), Some("sql-charts"));
        assert_eq!(ws.panels.len(), 2);
        assert_eq!(ws.panels[0].mod_name, "sql-charts");
        assert_eq!(ws.panels[1].mod_name, "subagent-pane");
        assert_eq!(ws.panels[1].when.as_deref(), Some("hasSubagents"));
    }
}
