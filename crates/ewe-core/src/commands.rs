//! 统一斜杠命令（Slash Commands）与 Skills 领域模块：
//! - 发现并聚合四类来源：内置工作台命令、用户/工作区 Skills（`.agents/skills` / `.claude/skills`）、
//!   Markdown 自定义命令（`.claude/commands` / `.agents/commands`）、以及底层 ACP/Sheepcote 原生命令；
//! - 复用 `ProjectTrustStore` 管控工作区 Skills/Commands 安全边界；
//! - 持久化学习到的 ACP 会话命令目录（`CommandCatalogStore`），解决空会话懒打开前的命令发现问题；
//! - 提供 `v1.commands.list` 宿主 RPC 与 Prompt 展开/Skill 注入工具函数。

use crate::{
    agent::{AgentManager, SessionScope},
    bot::BotStore,
    bridge::Bridge,
    host::{HostModule, HostRegistry, host_methods},
    project::ProjectStore,
    trust::ProjectTrustStore,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_COMMAND_FILE_BYTES: u64 = 256 * 1024;
const MAX_COMMAND_SCAN_DEPTH: usize = 4;
const BRIDGE_COMMAND_LIST_TIMEOUT: Duration = Duration::from_millis(2500);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlashCommandKind {
    Builtin,
    Skill,
    PromptCommand,
    AgentNative,
}

impl SlashCommandKind {
    pub fn parse_lossy(raw: Option<&str>) -> Option<Self> {
        match raw?.trim().to_ascii_lowercase().as_str() {
            "builtin" => Some(Self::Builtin),
            "skill" => Some(Self::Skill),
            "prompt_command" | "command" | "prompt" => Some(Self::PromptCommand),
            "agent_native" | "agent" | "mcp_prompt" | "mcp" => Some(Self::AgentNative),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlashCommandSource {
    Builtin,
    User,
    Workspace,
    Agent,
    Mcp,
}

impl SlashCommandSource {
    pub fn parse_lossy(raw: Option<&str>) -> Option<Self> {
        match raw?.trim().to_ascii_lowercase().as_str() {
            "builtin" => Some(Self::Builtin),
            "user" => Some(Self::User),
            "workspace" | "project" => Some(Self::Workspace),
            "agent" => Some(Self::Agent),
            "mcp" => Some(Self::Mcp),
            _ => None,
        }
    }
}

/// 底层 ACP / Sheepcote 广播的单个原生斜杠命令选项（保存在 `Conversation` 与持久化缓存中）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCommandOption {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// 随用户消息持久化的激活态 Skill 徽章元数据（气泡展示与 Prompt 正文解耦）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvokedSkill {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// 随用户消息持久化的斜杠命令调用元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvokedCommand {
    pub name: String,
    pub kind: SlashCommandKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
}

/// 暴露给前端聊天框补全菜单的统一斜杠命令条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlashCommandItem {
    pub id: String,
    pub name: String,
    pub description: String,
    pub kind: SlashCommandKind,
    pub source: SlashCommandSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    #[serde(default)]
    pub accepts_args: bool,
    #[serde(default)]
    pub recommended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub native_supported: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<SessionScope>,
}

/// 跨会话持久化缓存：记录每个 `(machine, profile, cwd)` 上次从 ACP 会话学到的命令列表，
/// 避免新会话尚未 `session_open` 时 `/` 菜单缺少后端命令。
#[derive(Debug, Default)]
pub struct CommandCatalogStore {
    persist_path: Option<PathBuf>,
    entries: BTreeMap<String, Vec<AgentCommandOption>>,
}

impl CommandCatalogStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load_or_new(persist_path: impl AsRef<Path>) -> Self {
        let path = persist_path.as_ref().to_path_buf();
        let entries = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<BTreeMap<String, Vec<AgentCommandOption>>>(&raw).ok())
            .unwrap_or_default();
        Self {
            persist_path: Some(path),
            entries,
        }
    }

    fn key(machine_id: Option<&str>, profile_id: &str, cwd: Option<&str>) -> String {
        let m = machine_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "local")
            .unwrap_or("local");
        let p = profile_id.trim();
        let c = cwd.map(str::trim).unwrap_or("");
        format!("{m}|{p}|{c}")
    }

    pub fn learn_session_commands(
        &mut self,
        machine_id: Option<&str>,
        profile_id: &str,
        cwd: Option<&str>,
        commands: &[AgentCommandOption],
    ) -> bool {
        if profile_id.trim().is_empty() || commands.is_empty() {
            return false;
        }
        let mut changed = false;
        let specific_key = Self::key(machine_id, profile_id, cwd);
        if self.entries.get(&specific_key).map(Vec::as_slice) != Some(commands) {
            self.entries.insert(specific_key, commands.to_vec());
            changed = true;
        }
        let fallback_key = Self::key(machine_id, profile_id, None);
        if self.entries.get(&fallback_key).map(Vec::as_slice) != Some(commands) {
            self.entries.insert(fallback_key, commands.to_vec());
            changed = true;
        }
        if changed {
            self.save_to_disk();
        }
        changed
    }

    pub fn lookup(
        &self,
        machine_id: Option<&str>,
        profile_id: &str,
        cwd: Option<&str>,
    ) -> Vec<AgentCommandOption> {
        if profile_id.trim().is_empty() {
            return Vec::new();
        }
        if let Some(c) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(cmds) = self.entries.get(&Self::key(machine_id, profile_id, Some(c))) {
                if !cmds.is_empty() {
                    return cmds.clone();
                }
            }
        }
        self.entries
            .get(&Self::key(machine_id, profile_id, None))
            .cloned()
            .unwrap_or_default()
    }

    fn save_to_disk(&self) {
        let Some(ref path) = self.persist_path else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json_str) = serde_json::to_string_pretty(&self.entries) {
            let _ = fs::write(path, json_str);
        }
    }
}

/// 内置工作台斜杠命令（客户端/宿主侧直接执行，静态标注适用作用域）。
pub fn builtin_slash_commands() -> Vec<SlashCommandItem> {
    let all_scopes = vec![SessionScope::Chat, SessionScope::Code, SessionScope::Ewe];
    let chat_code = vec![SessionScope::Chat, SessionScope::Code];
    let code_only = vec![SessionScope::Code];
    let ewe_only = vec![SessionScope::Ewe];
    vec![
        SlashCommandItem {
            id: "builtin:clear".into(),
            name: "clear".into(),
            description: "Start a new conversation".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: None,
            accepts_args: false,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: all_scopes.clone(),
        },
        SlashCommandItem {
            id: "builtin:mode".into(),
            name: "mode".into(),
            description: "Cycle Plan / Ask / Accept Edits / Auto permission tier".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: Some("<plan|ask|accept_edits|auto>".into()),
            accepts_args: true,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: code_only.clone(),
        },
        SlashCommandItem {
            id: "builtin:plan".into(),
            name: "plan".into(),
            description: "Switch current Code session to read-only Plan tier".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: None,
            accepts_args: false,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: code_only.clone(),
        },
        SlashCommandItem {
            id: "builtin:diff".into(),
            name: "diff".into(),
            description: "Open the Changes / Diff panel for current workspace".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: None,
            accepts_args: false,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: code_only.clone(),
        },
        SlashCommandItem {
            id: "builtin:context".into(),
            name: "context".into(),
            description: "Open Context & AGENTS.md drawer".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: None,
            accepts_args: false,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: code_only,
        },
        SlashCommandItem {
            id: "builtin:model".into(),
            name: "model".into(),
            description: "Switch model family or pin a specific model".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: Some("<model|family>".into()),
            accepts_args: true,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: all_scopes.clone(),
        },
        SlashCommandItem {
            id: "builtin:effort".into(),
            name: "effort".into(),
            description: "Set reasoning effort level".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: Some("<level>".into()),
            accepts_args: true,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: all_scopes.clone(),
        },
        SlashCommandItem {
            id: "builtin:bot".into(),
            name: "bot".into(),
            description: "Select or clear the active @bot persona".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: Some("<@tag|none>".into()),
            accepts_args: true,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: chat_code,
        },
        SlashCommandItem {
            id: "builtin:settings".into(),
            name: "settings".into(),
            description: "Open Settings".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: None,
            accepts_args: false,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: all_scopes,
        },
        SlashCommandItem {
            id: "builtin:inspect".into(),
            name: "inspect".into(),
            description: "Inspect live UI slots and diagnostics".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: None,
            accepts_args: false,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: ewe_only.clone(),
        },
        SlashCommandItem {
            id: "builtin:memory".into(),
            name: "memory".into(),
            description: "Inspect @ewe memory and Dreaming candidates".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: None,
            accepts_args: false,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: ewe_only.clone(),
        },
        SlashCommandItem {
            id: "builtin:telemetry".into(),
            name: "telemetry".into(),
            description: "Show self-evolution telemetry metrics".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: None,
            accepts_args: false,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: ewe_only.clone(),
        },
        SlashCommandItem {
            id: "builtin:rollback".into(),
            name: "rollback".into(),
            description: "Review rollback options for recent changes".into(),
            kind: SlashCommandKind::Builtin,
            source: SlashCommandSource::Builtin,
            argument_hint: None,
            accepts_args: false,
            recommended: false,
            skill_path: None,
            profile_id: None,
            native_supported: false,
            scopes: ewe_only,
        },
    ]
}

#[derive(Debug, Default)]
struct ParsedFrontmatter {
    name: Option<String>,
    description: Option<String>,
    argument_hint: Option<String>,
    user_invocable: bool,
}

fn split_frontmatter(raw: &str) -> (ParsedFrontmatter, String) {
    let normalized = raw.replace("\r\n", "\n");
    let mut meta = ParsedFrontmatter {
        user_invocable: true,
        ..Default::default()
    };
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return (meta, normalized);
    };
    let mut offset = 0usize;
    let mut closing = None;
    for line in rest.split_inclusive('\n') {
        if line.trim() == "---" {
            closing = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let Some((fm_end, body_start)) = closing else {
        return (meta, normalized);
    };
    let fm_str = &rest[..fm_end];
    let body = rest[body_start..].trim().to_string();

    if let Ok(Value::Object(map)) = serde_saphyr::from_str::<Value>(fm_str) {
        let get_str = |keys: &[&str]| -> Option<String> {
            for k in keys {
                if let Some(v) = map.get(*k) {
                    let s = match v {
                        Value::String(s) => Some(s.trim().to_string()),
                        Value::Number(n) => Some(n.to_string()),
                        Value::Bool(b) => Some(b.to_string()),
                        _ => None,
                    };
                    if let Some(s) = s.filter(|s| !s.is_empty()) {
                        return Some(s);
                    }
                }
            }
            None
        };
        meta.name = get_str(&["name"]);
        meta.description = get_str(&["description"]);
        meta.argument_hint = get_str(&[
            "argument-hint",
            "argument_hint",
            "argumentHint",
            "input-hint",
            "input_hint",
        ]);
        for k in ["user-invocable", "user_invocable", "userInvocable"] {
            if let Some(v) = map.get(k) {
                if v.as_bool() == Some(false)
                    || v.as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("false") || s == "0")
                {
                    meta.user_invocable = false;
                }
            }
        }
    } else {
        // 简单行级兜底，防止非严格 YAML 引号（如 description 含冒号）导致整文件被跳过
        for line in fm_str.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((k, v)) = trimmed.split_once(':') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .trim()
                .to_string();
            if val.is_empty() {
                continue;
            }
            match key.as_str() {
                "name" => meta.name = Some(val),
                "description" => meta.description = Some(val),
                "argument-hint" | "argument_hint" | "argumenthint" | "input-hint"
                | "input_hint" => meta.argument_hint = Some(val),
                "user-invocable" | "user_invocable" | "userinvocable" => {
                    if val.eq_ignore_ascii_case("false") || val == "0" {
                        meta.user_invocable = false;
                    }
                }
                _ => {}
            }
        }
    }

    (meta, body)
}

fn first_nonempty_summary(body: &str) -> String {
    for line in body.lines() {
        let trimmed = line.trim().trim_start_matches('#').trim();
        if !trimmed.is_empty() {
            let mut s: String = trimmed.chars().take(120).collect();
            if trimmed.chars().count() > 120 {
                s.push('…');
            }
            return s;
        }
    }
    String::new()
}

fn read_safe_markdown(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_COMMAND_FILE_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn scan_skills_dir(dir: &Path, source: SlashCommandSource, out: &mut Vec<(SlashCommandItem, String)>) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();
    for entry in entries {
        let Ok(m) = fs::symlink_metadata(&entry) else {
            continue;
        };
        if m.file_type().is_symlink() || !m.is_dir() {
            continue;
        }
        let skill_md = entry.join("SKILL.md");
        let Some(raw) = read_safe_markdown(&skill_md) else {
            continue;
        };
        let (fm, body) = split_frontmatter(&raw);
        if !fm.user_invocable {
            continue;
        }
        let fallback_name = entry
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string();
        let name = fm
            .name
            .unwrap_or(fallback_name)
            .trim()
            .trim_start_matches('/')
            .to_string();
        if name.is_empty() {
            continue;
        }
        let description = fm
            .description
            .unwrap_or_else(|| first_nonempty_summary(&body));
        let path_str = skill_md.display().to_string();
        out.push((
            SlashCommandItem {
                id: format!("skill:{name}"),
                name,
                description,
                kind: SlashCommandKind::Skill,
                source,
                argument_hint: fm.argument_hint,
                accepts_args: true,
                recommended: false,
                skill_path: Some(path_str),
                profile_id: None,
                native_supported: false,
                scopes: Vec::new(),
            },
            body,
        ));
    }
}

fn scan_commands_dir_recursive(
    root: &Path,
    dir: &Path,
    depth: usize,
    source: SlashCommandSource,
    out: &mut Vec<(SlashCommandItem, String)>,
) {
    if depth > MAX_COMMAND_SCAN_DEPTH {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();
    for entry in entries {
        let Ok(m) = fs::symlink_metadata(&entry) else {
            continue;
        };
        if m.file_type().is_symlink() {
            continue;
        }
        if m.is_dir() {
            scan_commands_dir_recursive(root, &entry, depth + 1, source, out);
            continue;
        }
        if !m.is_file()
            || !entry
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            continue;
        }
        let Some(raw) = read_safe_markdown(&entry) else {
            continue;
        };
        let (fm, body) = split_frontmatter(&raw);
        if !fm.user_invocable {
            continue;
        }
        let rel = entry.strip_prefix(root).unwrap_or(&entry);
        let derived_name = rel
            .with_extension("")
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect::<Vec<_>>()
            .join(":");
        let name = fm
            .name
            .unwrap_or(derived_name)
            .trim()
            .trim_start_matches('/')
            .to_string();
        if name.is_empty() {
            continue;
        }
        let description = fm
            .description
            .unwrap_or_else(|| first_nonempty_summary(&body));
        let accepts_args = fm.argument_hint.is_some()
            || body.contains("$ARGUMENTS")
            || body.contains("$1");
        out.push((
            SlashCommandItem {
                id: format!("cmd:{name}"),
                name,
                description,
                kind: SlashCommandKind::PromptCommand,
                source,
                argument_hint: fm.argument_hint,
                accepts_args,
                recommended: false,
                skill_path: Some(entry.display().to_string()),
                profile_id: None,
                native_supported: false,
                scopes: Vec::new(),
            },
            body,
        ));
    }
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// 扫描本机用户目录与（受信任）工作区目录中的 Skills 与 Markdown Commands。
pub fn discover_local_commands(
    config_dir: Option<&Path>,
    cwd: Option<&Path>,
    include_workspace: bool,
) -> Vec<(SlashCommandItem, String)> {
    let mut raw = Vec::new();
    if let Some(cfg) = config_dir {
        scan_skills_dir(&cfg.join("skills"), SlashCommandSource::User, &mut raw);
        let cfg_cmds = cfg.join("commands");
        scan_commands_dir_recursive(&cfg_cmds, &cfg_cmds, 0, SlashCommandSource::User, &mut raw);
    }
    if let Some(home) = user_home_dir() {
        scan_skills_dir(&home.join(".agents/skills"), SlashCommandSource::User, &mut raw);
        scan_skills_dir(&home.join(".claude/skills"), SlashCommandSource::User, &mut raw);
        let a_cmds = home.join(".agents/commands");
        scan_commands_dir_recursive(&a_cmds, &a_cmds, 0, SlashCommandSource::User, &mut raw);
        let c_cmds = home.join(".claude/commands");
        scan_commands_dir_recursive(&c_cmds, &c_cmds, 0, SlashCommandSource::User, &mut raw);
    }
    if include_workspace
        && let Some(ws) = cwd
    {
        scan_skills_dir(&ws.join(".agents/skills"), SlashCommandSource::Workspace, &mut raw);
        scan_skills_dir(&ws.join(".claude/skills"), SlashCommandSource::Workspace, &mut raw);
        let a_cmds = ws.join(".agents/commands");
        scan_commands_dir_recursive(&a_cmds, &a_cmds, 0, SlashCommandSource::Workspace, &mut raw);
        let c_cmds = ws.join(".claude/commands");
        scan_commands_dir_recursive(&c_cmds, &c_cmds, 0, SlashCommandSource::Workspace, &mut raw);
    }

    // 同名按后者优先去重（workspace 覆盖 user）
    let mut dedup: Vec<(SlashCommandItem, String)> = Vec::new();
    for entry in raw {
        let key = entry.0.name.to_ascii_lowercase();
        if let Some(pos) = dedup
            .iter()
            .position(|(item, _)| item.name.to_ascii_lowercase() == key)
        {
            dedup[pos] = entry;
        } else {
            dedup.push(entry);
        }
    }
    dedup
}

/// 按名称安全读取本机已发现的 Skill / Command 正文（绝不接受任意原始路径）。
pub fn read_local_command_body(
    config_dir: Option<&Path>,
    cwd: Option<&Path>,
    include_workspace: bool,
    name: &str,
    kind: Option<SlashCommandKind>,
) -> Option<(SlashCommandItem, String)> {
    let needle = name.trim().trim_start_matches('/').to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    discover_local_commands(config_dir, cwd, include_workspace)
        .into_iter()
        .find(|(item, _)| {
            item.name.to_ascii_lowercase() == needle && kind.is_none_or(|k| item.kind == k)
        })
}

/// 展开 `.claude/commands/*.md` 模板中的 `$ARGUMENTS` 与 `$1..$9` 占位符。
pub fn expand_prompt_command_template(body: &str, args: Option<&str>) -> String {
    let args_trimmed = args.map(str::trim).unwrap_or("");
    let has_placeholder = body.contains("$ARGUMENTS")
        || (1..=9).any(|idx| body.contains(&format!("${idx}")));
    if !has_placeholder {
        if args_trimmed.is_empty() {
            return body.trim().to_string();
        }
        return format!("{}\n\n{}", body.trim(), args_trimmed);
    }
    let mut expanded = body.replace("$ARGUMENTS", args_trimmed);
    let tokens: Vec<&str> = args_trimmed.split_whitespace().collect();
    for idx in (1..=9).rev() {
        let token = tokens.get(idx - 1).copied().unwrap_or("");
        expanded = expanded.replace(&format!("${idx}"), token);
    }
    expanded.trim().to_string()
}

/// 构造结构化 Skill 激活上下文块（跨 Claude / Codex / Gemini 通用，自动展开 `${SKILL_DIR}` / `${CLAUDE_SKILL_DIR}`）。
pub fn format_skill_injection_block(name: &str, path: Option<&str>, body: &str) -> String {
    let clean_name = name.trim().trim_start_matches('/');
    let skill_dir = path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|p| Path::new(p).parent());
    let expanded_body = crate::skills::expand_skill_dir_vars(body, skill_dir);
    match path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => format!(
            "<activated_skill name=\"{clean_name}\" path=\"{p}\">\n{}\n</activated_skill>",
            expanded_body.trim()
        ),
        None => format!(
            "<activated_skill name=\"{clean_name}\">\n{}\n</activated_skill>",
            expanded_body.trim()
        ),
    }
}

/// 校验指定工作区的 Skills / Commands 是否获准加载。
/// 返回 `(allow_workspace_scan, has_untrusted_workspace_skills)`。
pub fn check_workspace_skills_trust(
    cwd: Option<&Path>,
    dev_defaults: bool,
    trust: Option<&Arc<Mutex<ProjectTrustStore>>>,
) -> (bool, bool) {
    let Some(ws) = cwd else {
        return (false, false);
    };
    if dev_defaults {
        return (true, false);
    }
    let Ok(scan) = ProjectTrustStore::scan_workspace(ws) else {
        return (false, false);
    };
    if scan.skill_files.is_empty() && scan.command_files.is_empty() {
        return (true, false);
    }
    let Some(trust_store) = trust else {
        return (false, true);
    };
    let mut guard = trust_store.lock().unwrap();
    if guard.is_trusted(&scan, "skills") || guard.is_trusted(&scan, "bots") {
        (true, false)
    } else {
        guard.record_untrusted(scan);
        (false, true)
    }
}

fn infer_agent_command_kind(cmd: &AgentCommandOption) -> SlashCommandKind {
    if let Some(k) = SlashCommandKind::parse_lossy(cmd.kind.as_deref()) {
        return k;
    }
    SlashCommandKind::AgentNative
}

fn infer_agent_command_source(cmd: &AgentCommandOption) -> SlashCommandSource {
    if let Some(s) = SlashCommandSource::parse_lossy(cmd.source.as_deref()) {
        return s;
    }
    if cmd.name.starts_with("mcp__") || cmd.name.contains(':') {
        SlashCommandSource::Mcp
    } else {
        SlashCommandSource::Agent
    }
}

fn parse_agent_commands_json(val: &Value) -> Vec<AgentCommandOption> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(|s| s.trim().trim_start_matches('/'))
                .filter(|s| !s.is_empty())?
                .to_string();
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let input_hint = item
                .get("input_hint")
                .or_else(|| item.get("inputHint"))
                .or_else(|| item.get("input").and_then(|i| i.get("hint")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let source = item
                .get("source")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let path = item
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Some(AgentCommandOption {
                name,
                description,
                input_hint,
                kind,
                source,
                path,
            })
        })
        .collect()
}

pub fn merge_slash_commands(
    local_items: Vec<SlashCommandItem>,
    agent_items: Vec<AgentCommandOption>,
    profile_id: Option<&str>,
    recommended_skills: &HashSet<String>,
) -> Vec<SlashCommandItem> {
    let mut by_name: BTreeMap<String, SlashCommandItem> = BTreeMap::new();

    // 1. 内置工作台命令
    for item in builtin_slash_commands() {
        by_name.insert(item.name.to_ascii_lowercase(), item);
    }

    // 2. 本地（用户 + 受信任工作区）Skills & Prompt Commands
    for mut item in local_items {
        let key = item.name.to_ascii_lowercase();
        if recommended_skills.contains(&key) {
            item.recommended = true;
        }
        // 不覆盖内置 /clear /mode /model /effort /bot /settings；若冲突保持内置命令优先
        if let Some(existing) = by_name.get(&key)
            && existing.kind == SlashCommandKind::Builtin
        {
            continue;
        }
        by_name.insert(key, item);
    }

    // 3. 后端 ACP / Sheepcote 命令（实时 + 缓存 + 远端 Worker 扫描）
    for raw in agent_items {
        let clean_name = raw.name.trim().trim_start_matches('/').to_string();
        if clean_name.is_empty() {
            continue;
        }
        let key = clean_name.to_ascii_lowercase();
        let is_agent_origin = matches!(
            raw.source.as_deref(),
            None | Some("agent") | Some("mcp")
        );
        if let Some(existing) = by_name.get_mut(&key) {
            if existing.kind == SlashCommandKind::Builtin {
                // 内置工作台命令保留客户端路由，但标记底层也支持
                if is_agent_origin {
                    existing.native_supported = true;
                }
                continue;
            }
            if is_agent_origin {
                existing.native_supported = true;
                if existing.profile_id.is_none() {
                    existing.profile_id = profile_id.map(str::to_string);
                }
            }
            if existing.description.is_empty() && !raw.description.is_empty() {
                existing.description = raw.description;
            }
            if existing.argument_hint.is_none() && raw.input_hint.is_some() {
                existing.argument_hint = raw.input_hint;
                existing.accepts_args = true;
            }
            if existing.skill_path.is_none() && raw.path.is_some() {
                existing.skill_path = raw.path;
            }
            continue;
        }

        let kind = infer_agent_command_kind(&raw);
        let source = infer_agent_command_source(&raw);
        let accepts_args = raw.input_hint.is_some() || kind == SlashCommandKind::Skill;
        let recommended = recommended_skills.contains(&key);
        let id_prefix = match kind {
            SlashCommandKind::Skill => "skill",
            SlashCommandKind::PromptCommand => "cmd",
            SlashCommandKind::AgentNative => "agent",
            SlashCommandKind::Builtin => "builtin",
        };
        by_name.insert(
            key,
            SlashCommandItem {
                id: format!("{id_prefix}:{clean_name}"),
                name: clean_name,
                description: raw.description,
                kind,
                source,
                argument_hint: raw.input_hint,
                accepts_args,
                recommended,
                skill_path: raw.path,
                profile_id: profile_id.map(str::to_string),
                native_supported: is_agent_origin,
                scopes: Vec::new(),
            },
        );
    }

    let mut out: Vec<SlashCommandItem> = by_name.into_values().collect();
    out.sort_by(|a, b| {
        let rank = |item: &SlashCommandItem| -> u8 {
            if item.recommended {
                return 0;
            }
            match item.kind {
                SlashCommandKind::Skill => 1,
                SlashCommandKind::PromptCommand => 2,
                SlashCommandKind::AgentNative => 3,
                SlashCommandKind::Builtin => 4,
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    out
}

/// 宿主 `v1.commands.*` 能力模块。
pub struct CommandModule {
    manager: Arc<Mutex<AgentManager>>,
    projects: Arc<Mutex<ProjectStore>>,
    bots: Arc<Mutex<BotStore>>,
    agent_profiles: Arc<Mutex<Value>>,
    catalog: Arc<Mutex<CommandCatalogStore>>,
    skills: Option<Arc<Mutex<crate::skills::SkillStore>>>,
    trust: Option<Arc<Mutex<ProjectTrustStore>>>,
    bridge: Option<Arc<dyn Bridge>>,
    config_dir: PathBuf,
    dev_defaults: bool,
}

impl CommandModule {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        manager: Arc<Mutex<AgentManager>>,
        projects: Arc<Mutex<ProjectStore>>,
        bots: Arc<Mutex<BotStore>>,
        agent_profiles: Arc<Mutex<Value>>,
        catalog: Arc<Mutex<CommandCatalogStore>>,
        trust: Option<Arc<Mutex<ProjectTrustStore>>>,
        bridge: Option<Arc<dyn Bridge>>,
        config_dir: PathBuf,
        dev_defaults: bool,
    ) -> Self {
        Self {
            manager,
            projects,
            bots,
            agent_profiles,
            catalog,
            skills: None,
            trust,
            bridge,
            config_dir,
            dev_defaults,
        }
    }

    pub fn with_skills(mut self, skills: Arc<Mutex<crate::skills::SkillStore>>) -> Self {
        self.skills = Some(skills);
        self
    }
}

impl HostModule for CommandModule {
    fn name(&self) -> &'static str {
        "commands"
    }

    fn register(&self, reg: &mut HostRegistry) {
        let manager = Arc::clone(&self.manager);
        let projects = Arc::clone(&self.projects);
        let bots = Arc::clone(&self.bots);
        let agent_profiles = Arc::clone(&self.agent_profiles);
        let catalog = Arc::clone(&self.catalog);
        let skills = self.skills.clone();
        let trust = self.trust.clone();
        let bridge = self.bridge.clone();
        let config_dir = self.config_dir.clone();
        let dev_defaults = self.dev_defaults;

        reg.register_method(
            host_methods::COMMANDS_LIST,
            Arc::new(move |payload| {
                let manager = Arc::clone(&manager);
                let projects = Arc::clone(&projects);
                let bots = Arc::clone(&bots);
                let agent_profiles = Arc::clone(&agent_profiles);
                let catalog = Arc::clone(&catalog);
                let skills = skills.clone();
                let trust = trust.clone();
                let bridge = bridge.clone();
                let config_dir = config_dir.clone();

                Box::pin(async move {
                    let conv_id = payload["conversationId"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let req_machine = payload["machineId"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != "local")
                        .map(str::to_string);
                    let req_profile = payload["profileId"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let req_project = payload["projectId"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let req_cwd = payload["cwd"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let req_bot = payload["botTag"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let req_scope = payload
                        .get("scope")
                        .and_then(Value::as_str)
                        .and_then(SessionScope::parse);
                    let refresh = payload["refresh"].as_bool().unwrap_or(false);

                    let conv = {
                        let guard = manager.lock().unwrap();
                        conv_id
                            .as_deref()
                            .and_then(|id| guard.get(id))
                            .unwrap_or_else(|| guard.active_conversation())
                    };
                    let effective_scope = req_scope.unwrap_or(conv.scope);

                    let project = req_project
                        .as_deref()
                        .or(conv.project_id.as_deref())
                        .and_then(|id| projects.lock().unwrap().get(id));

                    let target_cwd = req_cwd
                        .or_else(|| conv.cwd.clone())
                        .or_else(|| project.as_ref().and_then(|p| p.workspace_path.clone()))
                        .or_else(|| {
                            if dev_defaults {
                                std::env::current_dir()
                                    .ok()
                                    .map(|p| p.to_string_lossy().into_owned())
                            } else {
                                None
                            }
                        });

                    let local_mid = bridge.as_ref().and_then(|b| b.machine_id());
                    let target_machine = req_machine
                        .or_else(|| conv.machine_id.clone())
                        .or_else(|| project.as_ref().and_then(|p| p.machine_id.clone()))
                        .filter(|m| {
                            !m.is_empty()
                                && m != "local"
                                && local_mid.as_deref() != Some(m.as_str())
                        });
                    let is_remote = target_machine.is_some();

                    let target_profile = req_profile
                        .or_else(|| conv.profile_id.clone())
                        .or_else(|| {
                            let profs = agent_profiles.lock().unwrap();
                            profs
                                .get("items")
                                .and_then(Value::as_array)
                                .and_then(|arr| {
                                    arr.iter()
                                        .find(|p| {
                                            p.get("available").and_then(Value::as_bool) == Some(true)
                                                && p.get("auth_status").and_then(Value::as_str)
                                                    == Some("ready")
                                        })
                                        .or_else(|| {
                                            arr.iter().find(|p| {
                                                p.get("available").and_then(Value::as_bool)
                                                    == Some(true)
                                            })
                                        })
                                        .and_then(|p| p.get("profile_id").and_then(Value::as_str))
                                        .map(str::to_string)
                                })
                        });

                    let active_bot_tag = req_bot.or_else(|| conv.active_bot_tag.clone());
                    let recommended_skills: HashSet<String> = active_bot_tag
                        .as_deref()
                        .and_then(|tag| bots.lock().unwrap().resolve_tag(tag))
                        .and_then(|bot| {
                            bot.metadata
                                .get("skills")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(Value::as_str)
                                        .map(|s| s.trim().trim_start_matches('/').to_ascii_lowercase())
                                        .filter(|s| !s.is_empty())
                                        .collect()
                                })
                        })
                        .unwrap_or_default();

                    let mut agent_cmds: Vec<AgentCommandOption> = Vec::new();
                    // 1. 当前会话已收到的实时 ACP commands
                    if !conv.available_commands.is_empty() {
                        agent_cmds.extend(conv.available_commands.iter().cloned());
                    }
                    // 2. 持久化 CommandCatalog 中按 (machine, profile, cwd) 学到的 ACP commands
                    if let Some(ref pid) = target_profile {
                        let cached = catalog.lock().unwrap().lookup(
                            target_machine.as_deref(),
                            pid,
                            target_cwd.as_deref(),
                        );
                        agent_cmds.extend(cached);
                    }
                    // 3. Profile 静态探测携带的 available_commands（如 pi）
                    if let Some(ref pid) = target_profile {
                        let profs = agent_profiles.lock().unwrap();
                        if let Some(items) = profs.get("items").and_then(Value::as_array)
                            && let Some(matched) = items.iter().find(|p| {
                                p.get("profile_id").and_then(Value::as_str) == Some(pid.as_str())
                            })
                            && let Some(raw_cmds) = matched.get("available_commands")
                        {
                            agent_cmds.extend(parse_agent_commands_json(raw_cmds));
                        }
                    }

                    // 4. 向 Sheepcote Worker 查询 `agent.command_list`（热会话命令 + 远端 Worker 扫描）
                    if let Some(ref br) = bridge {
                        let mut rpc_params = json!({ "refresh": refresh });
                        if let Some(ref m) = target_machine {
                            rpc_params["machine"] = json!(m);
                        }
                        if let Some(ref p) = target_profile {
                            rpc_params["profile_id"] = json!(p);
                        }
                        if let Some(ref sid) = conv.backend_session_id {
                            rpc_params["session_id"] = json!(sid);
                        }
                        if let Some(ref c) = target_cwd {
                            rpc_params["cwd"] = json!(c);
                        }
                        if let Ok(Ok(res)) = tokio::time::timeout(
                            BRIDGE_COMMAND_LIST_TIMEOUT,
                            br.rpc("agent.command_list", rpc_params),
                        )
                        .await
                        {
                            let mut remote_cmds =
                                parse_agent_commands_json(&res["items"]);
                            // 本机模式仍以 ewe-core 的 ProjectTrustStore 信任闸门为准，
                            // 过滤掉 Worker 扫描出的未信任 workspace 文件项。
                            if !is_remote {
                                let (ws_trusted, _) = check_workspace_skills_trust(
                                    target_cwd.as_deref().map(Path::new),
                                    dev_defaults,
                                    trust.as_ref(),
                                );
                                if !ws_trusted {
                                    remote_cmds.retain(|c| {
                                        !matches!(c.source.as_deref(), Some("workspace"))
                                    });
                                }
                            }
                            agent_cmds.extend(remote_cmds);
                        }
                    }

                    // 5. 本机文件系统 Skills & Markdown Commands（受 ProjectTrustStore 信任闸门与 SkillStore 启停策略保护）
                    let (local_items, untrusted_ws) = if !is_remote {
                        let (ws_trusted, has_untrusted) = check_workspace_skills_trust(
                            target_cwd.as_deref().map(Path::new),
                            dev_defaults,
                            trust.as_ref(),
                        );
                        let effective_project_id =
                            req_project.as_deref().or(conv.project_id.as_deref());
                        if let Some(ref skill_store) = skills {
                            // Skills 走 SkillStore（含 Hub 镜像、启停过滤、Claude 兼容开关）
                            let mut items: Vec<SlashCommandItem> = skill_store
                                .lock()
                                .unwrap()
                                .active_skills(
                                    target_cwd.as_deref().map(Path::new),
                                    ws_trusted,
                                    effective_project_id,
                                )
                                .into_iter()
                                .filter(|(rec, _)| rec.user_invocable)
                                .map(|(rec, _)| {
                                    let source = match rec.origin {
                                        crate::skills::SkillOrigin::Workspace => {
                                            SlashCommandSource::Workspace
                                        }
                                        _ => SlashCommandSource::User,
                                    };
                                    SlashCommandItem {
                                        id: format!("skill:{}", rec.name),
                                        name: rec.name,
                                        description: rec.description,
                                        kind: SlashCommandKind::Skill,
                                        source,
                                        argument_hint: rec.argument_hint,
                                        accepts_args: true,
                                        recommended: false,
                                        skill_path: rec.skill_md_path,
                                        profile_id: None,
                                        native_supported: false,
                                        scopes: rec.scopes,
                                    }
                                })
                                .collect();
                            // Prompt Commands 继续从本地 commands/ 目录扫描
                            let discovered_cmds = discover_local_commands(
                                if dev_defaults { None } else { Some(config_dir.as_path()) },
                                target_cwd.as_deref().map(Path::new),
                                ws_trusted,
                            );
                            items.extend(
                                discovered_cmds
                                    .into_iter()
                                    .filter(|(it, _)| it.kind == SlashCommandKind::PromptCommand)
                                    .map(|(it, _)| it),
                            );
                            (items, has_untrusted)
                        } else {
                            let discovered = discover_local_commands(
                                if dev_defaults { None } else { Some(config_dir.as_path()) },
                                target_cwd.as_deref().map(Path::new),
                                ws_trusted,
                            );
                            (
                                discovered.into_iter().map(|(item, _)| item).collect(),
                                has_untrusted,
                            )
                        }
                    } else if let Some(ref skill_store) = skills {
                        // 远端机器会话也可用 Hub 托管的纯文本 Skills
                        let items: Vec<SlashCommandItem> = skill_store
                            .lock()
                            .unwrap()
                            .active_skills(None, false, req_project.as_deref().or(conv.project_id.as_deref()))
                            .into_iter()
                            .filter(|(rec, _)| {
                                rec.user_invocable
                                    && matches!(
                                        rec.origin,
                                        crate::skills::SkillOrigin::Hub
                                            | crate::skills::SkillOrigin::EweUser
                                    )
                            })
                            .map(|(rec, _)| SlashCommandItem {
                                id: format!("skill:{}", rec.name),
                                name: rec.name,
                                description: rec.description,
                                kind: SlashCommandKind::Skill,
                                source: SlashCommandSource::User,
                                argument_hint: rec.argument_hint,
                                accepts_args: true,
                                recommended: false,
                                skill_path: rec.skill_md_path,
                                profile_id: None,
                                native_supported: false,
                                scopes: rec.scopes,
                            })
                            .collect();
                        (items, false)
                    } else {
                        (Vec::new(), false)
                    };

                    let mut items = merge_slash_commands(
                        local_items,
                        agent_cmds,
                        target_profile.as_deref(),
                        &recommended_skills,
                    );
                    items.retain(|it| it.scopes.is_empty() || it.scopes.contains(&effective_scope));
                    Ok(json!({
                        "items": items,
                        "untrustedWorkspaceSkills": untrusted_ws,
                    }))
                })
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_local_skills_and_expands_prompt_command_arguments() {
        let root = std::env::temp_dir().join(format!(
            "ewe-commands-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join(".agents/skills/ui-spec")).unwrap();
        fs::write(
            root.join(".agents/skills/ui-spec/SKILL.md"),
            "---\nname: ui-spec\ndescription: Single-tree UI spec\n---\nAlways use theme() tokens.\n",
        )
        .unwrap();
        fs::create_dir_all(root.join(".claude/commands/pr")).unwrap();
        fs::write(
            root.join(".claude/commands/pr/review.md"),
            "---\ndescription: Review a PR\nargument-hint: \"<pr-number>\"\n---\nReview PR #$1 with notes: $ARGUMENTS\n",
        )
        .unwrap();

        let found = discover_local_commands(None, Some(&root), true);
        let _ = fs::remove_dir_all(&root);
        let ui = found
            .iter()
            .find(|(item, _)| item.name == "ui-spec")
            .expect("ui-spec skill found");
        assert_eq!(ui.0.kind, SlashCommandKind::Skill);
        assert_eq!(ui.0.source, SlashCommandSource::Workspace);

        let rev = found
            .iter()
            .find(|(item, _)| item.name == "pr:review")
            .expect("pr:review command found");
        assert_eq!(rev.0.kind, SlashCommandKind::PromptCommand);
        assert_eq!(rev.0.argument_hint.as_deref(), Some("<pr-number>"));
        assert!(rev.0.accepts_args);

        let expanded = expand_prompt_command_template(&rev.1, Some("42 focus on perf"));
        assert_eq!(expanded, "Review PR #42 with notes: 42 focus on perf");
    }

    #[test]
    fn merges_and_ranks_recommended_skills_above_other_commands() {
        let local = vec![
            SlashCommandItem {
                id: "skill:ui-spec".into(),
                name: "ui-spec".into(),
                description: "UI spec".into(),
                kind: SlashCommandKind::Skill,
                source: SlashCommandSource::Workspace,
                argument_hint: None,
                accepts_args: true,
                recommended: false,
                skill_path: Some("/repo/.agents/skills/ui-spec/SKILL.md".into()),
                profile_id: None,
                native_supported: false,
                scopes: Vec::new(),
            },
            SlashCommandItem {
                id: "skill:other".into(),
                name: "other".into(),
                description: "Other skill".into(),
                kind: SlashCommandKind::Skill,
                source: SlashCommandSource::User,
                argument_hint: None,
                accepts_args: true,
                recommended: false,
                skill_path: None,
                profile_id: None,
                native_supported: false,
                scopes: Vec::new(),
            },
        ];
        let agent = vec![
            AgentCommandOption {
                name: "ui-spec".into(),
                description: "".into(),
                input_hint: None,
                kind: None,
                source: Some("agent".into()),
                path: None,
            },
            AgentCommandOption {
                name: "compact".into(),
                description: "Compact context".into(),
                input_hint: None,
                kind: None,
                source: Some("agent".into()),
                path: None,
            },
        ];
        let rec: HashSet<String> = ["ui-spec".to_string()].into_iter().collect();
        let merged = merge_slash_commands(local, agent, Some("claude"), &rec);

        assert_eq!(merged[0].name, "ui-spec");
        assert!(merged[0].recommended);
        assert!(merged[0].native_supported);
        assert_eq!(merged[0].kind, SlashCommandKind::Skill);

        let compact = merged.iter().find(|i| i.name == "compact").unwrap();
        assert_eq!(compact.kind, SlashCommandKind::AgentNative);
        assert!(compact.native_supported);
    }

    #[test]
    fn command_catalog_learns_and_falls_back_by_cwd() {
        let mut cat = CommandCatalogStore::new();
        let cmds = vec![AgentCommandOption {
            name: "compact".into(),
            description: "Compact".into(),
            input_hint: None,
            kind: None,
            source: Some("agent".into()),
            path: None,
        }];
        assert!(cat.learn_session_commands(None, "claude", Some("/repo/a"), &cmds));
        assert_eq!(cat.lookup(None, "claude", Some("/repo/a")).len(), 1);
        assert_eq!(cat.lookup(None, "claude", Some("/repo/b")).len(), 1);
    }
}
