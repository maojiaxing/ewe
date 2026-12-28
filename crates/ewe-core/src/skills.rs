//! `Skill` 领域模型、策略持久化、安全导入/导出与 Sheepcote Hub 同步模块。
//!
//! 设计原则：
//! - 聚焦 Skill 原子域（不提前引入大一统 Plugin 运行时，仅预留可选 `package_id` 归属字段）；
//! - 内容源码与启停策略分离：启停开关统一落盘 `<config_dir>/skills-policy.json`，绝不修改外部 `~/.claude/` 文件；
//! - 外部生态（Claude Desktop / Claude Code 的 `~/.claude/skills` 与 `.zip`/`.skill`）收拢在独立兼容边界内；
//! - 支持离线优先的 Sheepcote Hub `store.*` 同步（`user:default:skills/*`，带 `expected_version` CAS 与本地镜像）。

use crate::{
    agent::SessionScope,
    bridge::Bridge,
    copy_store::write_atomic,
    host::{HostModule, HostRegistry, host_methods},
    project::ProjectStore,
    snapshot::{LiveSnapshotStore, topics},
    trust::ProjectTrustStore,
    validate_safe_id,
};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;
pub const MAX_IMPORT_FILES: usize = 128;
pub const MAX_IMPORT_TOTAL_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_L1_CATALOG_SKILLS: usize = 64;
pub const HUB_SKILLS_NAMESPACE: &str = "user:default:skills";
const HUB_RPC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillOrigin {
    /// 随 Sheepcote Hub 跨端同步托管的 Skill（本地落有只读镜像）
    Hub,
    /// 用户在 ewe 配置目录托管的独立 Skill（`$XDG_CONFIG_HOME/ewe/skills/<name>`）
    EweUser,
    /// 用户 `$HOME/.agents/skills/<name>` 通用规范目录
    AgentsUser,
    /// 本机 Claude Desktop / Claude Code 只读兼容发现（`$HOME/.claude/skills/<name>`）
    ClaudeUser,
    /// 受信任工作区目录（`<cwd>/.agents/skills/<name>` 或 `<cwd>/.claude/skills/<name>`）
    Workspace,
}

impl SkillOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::EweUser => "ewe_user",
            Self::AgentsUser => "agents_user",
            Self::ClaudeUser => "claude_user",
            Self::Workspace => "workspace",
        }
    }

    /// 合并优先级（数值越大优先级越高）。
    pub fn priority(self) -> u8 {
        match self {
            Self::Hub => 1,
            Self::ClaudeUser => 2,
            Self::AgentsUser => 3,
            Self::EweUser => 4,
            Self::Workspace => 5,
        }
    }

    pub fn is_managed_by_ewe(self) -> bool {
        matches!(self, Self::EweUser | Self::Hub)
    }
}

/// 按来源与内置自进化名称计算 Skill 默认适用作用域（零侵入外部 `SKILL.md`）。
pub fn default_skill_scopes(name: &str, origin: SkillOrigin) -> Vec<SessionScope> {
    let lower = name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "mod-authoring" | "ui-spec" | "ui-inspect" | "mod-evolution"
    ) {
        return vec![SessionScope::Ewe];
    }
    match origin {
        SkillOrigin::Workspace => vec![SessionScope::Code],
        SkillOrigin::Hub | SkillOrigin::EweUser | SkillOrigin::AgentsUser | SkillOrigin::ClaudeUser => {
            vec![SessionScope::Chat, SessionScope::Code]
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillCapabilities {
    #[serde(default)]
    pub has_scripts: bool,
    #[serde(default)]
    pub has_references: bool,
    #[serde(default)]
    pub has_assets: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
}

/// 暴露给 UI 与运行时的统一 Skill 记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillRecord {
    /// 稳定唯一标识（如 `ewe_user:ui-spec`、`claude_user:pdf`、`hub:release-notes`、`workspace:mod-authoring`）
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    #[serde(default = "default_true")]
    pub user_invocable: bool,
    #[serde(default)]
    pub disable_model_invocation: bool,
    pub origin: SkillOrigin,
    /// 为未来 Plugin 组合包预留的归属 ID（当前独立 Skill 为 `None`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_id: Option<String>,
    /// 该 Skill 当前是否生效（结合全局与可选项目覆盖计算）
    pub enabled: bool,
    /// 若存在更高优先级同名 Skill 覆盖当前条目，记录胜出者的 `id`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadowed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_md_path: Option<String>,
    #[serde(default)]
    pub capabilities: SkillCapabilities,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
    #[serde(default)]
    pub deletable: bool,
    #[serde(default)]
    pub hub_synced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_version: Option<u64>,
    /// 该 Skill 适用的对话模式作用域（来源于 `skills-policy.json` 覆盖或来源默认规则，绝不改动 `SKILL.md`）
    #[serde(default)]
    pub scopes: Vec<SessionScope>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSkillOverride {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub enabled_ids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub disabled_ids: BTreeSet<String>,
}

/// 持久化在 `<config_dir>/skills-policy.json` 中的策略状态（与 Skill 源码完全解耦）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillPolicy {
    #[serde(default = "default_policy_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub disabled_ids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_overrides: BTreeMap<String, ProjectSkillOverride>,
    /// 按 Skill ID 或名称覆盖适用作用域（`chat` / `code` / `ewe`），绝不写入 `SKILL.md` frontmatter
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub scope_overrides: BTreeMap<String, BTreeSet<SessionScope>>,
    /// 是否只读发现本机 `~/.claude/skills` 与受信任工作区 `.claude/skills`
    #[serde(default = "default_true")]
    pub claude_compat_enabled: bool,
    /// 是否在会话首轮自动向非原生发现后端注入 L1 `<available_skills>` 摘要索引
    #[serde(default = "default_true")]
    pub auto_catalog_enabled: bool,
    /// 最近一次同步到 Hub `policy.json` 的 CAS 版本号
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_policy_version: Option<u64>,
}

impl Default for SkillPolicy {
    fn default() -> Self {
        Self {
            version: default_policy_version(),
            disabled_ids: BTreeSet::new(),
            project_overrides: BTreeMap::new(),
            scope_overrides: BTreeMap::new(),
            claude_compat_enabled: true,
            auto_catalog_enabled: true,
            hub_policy_version: None,
        }
    }
}

/// 存储在 Sheepcote Hub `user:default:skills/skill/<name>` 与本地离线镜像中的 Skill 记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubSkillDocument {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    #[serde(default = "default_true")]
    pub user_invocable: bool,
    #[serde(default)]
    pub disable_model_invocation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_id: Option<String>,
    #[serde(default)]
    pub capabilities: SkillCapabilities,
    /// 完整 `SKILL.md` 原文（含 frontmatter，确保导出/跨端一致）
    pub raw_skill_md: String,
    /// 可选附加文本文件（相对路径 -> UTF-8 正文，用于小体积 `references/` / `scripts/` 跨端携带）
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_files: BTreeMap<String, String>,
    pub sha256: String,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_version: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HubSkillMirrorFile {
    #[serde(default)]
    skills: BTreeMap<String, HubSkillDocument>,
    #[serde(default)]
    last_synced_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillInspectResult {
    pub record: SkillRecord,
    pub raw_content: String,
    pub body: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedSkillFrontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    pub version: Option<String>,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub argument_hint: Option<String>,
    pub user_invocable: bool,
    pub disable_model_invocation: bool,
    pub allowed_tools: Vec<String>,
    pub package_id: Option<String>,
    pub diagnostics: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_policy_version() -> u32 {
    1
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn normalize_skill_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().trim_start_matches('/').chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch == '-' || ch == '_' || ch == ' ') && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > 64 {
        out.truncate(64);
        while out.ends_with('-') {
            out.pop();
        }
    }
    out
}

pub fn validate_skill_name(name: &str) -> Result<()> {
    anyhow::ensure!(
        !name.is_empty() && name.len() <= 64,
        "Skill 名称长度需在 1..=64 字符之间"
    );
    anyhow::ensure!(
        !name.starts_with('-') && !name.ends_with('-'),
        "Skill 名称不能以 `-` 开头或结尾: {name}"
    );
    anyhow::ensure!(
        name.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "Skill 名称仅允许小写字母、数字和连字符（a-z, 0-9, -）: {name}"
    );
    Ok(())
}

/// 解析 `SKILL.md` 的 YAML frontmatter 与 Markdown 正文（兼容 Agent Skills / Claude 规范）。
pub fn parse_skill_markdown(raw: &str) -> (ParsedSkillFrontmatter, String) {
    let normalized = raw.replace("\r\n", "\n");
    let mut meta = ParsedSkillFrontmatter {
        user_invocable: true,
        ..Default::default()
    };
    let Some(rest) = normalized.strip_prefix("---\n") else {
        meta.diagnostics
            .push("缺少 YAML frontmatter（建议声明 name 与 description）".to_string());
        return (meta, normalized.trim().to_string());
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
        meta.diagnostics
            .push("YAML frontmatter 未正确闭合（缺少结束 `---`）".to_string());
        return (meta, normalized.trim().to_string());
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
        let get_bool = |keys: &[&str]| -> Option<bool> {
            for k in keys {
                if let Some(v) = map.get(*k) {
                    if let Some(b) = v.as_bool() {
                        return Some(b);
                    }
                    if let Some(s) = v.as_str() {
                        if s.eq_ignore_ascii_case("true") || s == "1" {
                            return Some(true);
                        }
                        if s.eq_ignore_ascii_case("false") || s == "0" {
                            return Some(false);
                        }
                    }
                }
            }
            None
        };

        meta.name = get_str(&["name"]);
        meta.description = get_str(&["description"]);
        meta.version = get_str(&["version"]).or_else(|| {
            map.get("metadata")
                .and_then(Value::as_object)
                .and_then(|m| m.get("version"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
        meta.license = get_str(&["license"]);
        meta.compatibility = get_str(&["compatibility"]);
        meta.argument_hint = get_str(&[
            "argument-hint",
            "argument_hint",
            "argumentHint",
            "input-hint",
            "input_hint",
        ]);
        meta.package_id = get_str(&["package-id", "package_id", "packageId"]);
        if let Some(ui) = get_bool(&["user-invocable", "user_invocable", "userInvocable"]) {
            meta.user_invocable = ui;
        }
        if let Some(dmi) = get_bool(&[
            "disable-model-invocation",
            "disable_model_invocation",
            "disableModelInvocation",
        ]) {
            meta.disable_model_invocation = dmi;
        }
        for key in ["allowed-tools", "allowed_tools", "allowedTools"] {
            if let Some(v) = map.get(key) {
                match v {
                    Value::String(s) => {
                        meta.allowed_tools = s
                            .split(|c: char| c.is_whitespace() || c == ',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect();
                        break;
                    }
                    Value::Array(arr) => {
                        meta.allowed_tools = arr
                            .iter()
                            .filter_map(|it| it.as_str().map(str::trim))
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect();
                        break;
                    }
                    _ => {}
                }
            }
        }
    } else {
        meta.diagnostics
            .push("YAML frontmatter 使用降级行解析（建议为含冒号的字段加引号）".to_string());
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
                "version" => meta.version = Some(val),
                "license" => meta.license = Some(val),
                "compatibility" => meta.compatibility = Some(val),
                "argument-hint" | "argument_hint" | "argumenthint" | "input-hint"
                | "input_hint" => meta.argument_hint = Some(val),
                "user-invocable" | "user_invocable" | "userinvocable" => {
                    if val.eq_ignore_ascii_case("false") || val == "0" {
                        meta.user_invocable = false;
                    }
                }
                "disable-model-invocation"
                | "disable_model_invocation"
                | "disablemodelinvocation" => {
                    if val.eq_ignore_ascii_case("true") || val == "1" {
                        meta.disable_model_invocation = true;
                    }
                }
                "allowed-tools" | "allowed_tools" | "allowedtools" => {
                    meta.allowed_tools = val
                        .split(|c: char| c.is_whitespace() || c == ',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                _ => {}
            }
        }
    }

    if let Some(ref desc) = meta.description
        && desc.chars().count() > 1024
    {
        meta.diagnostics
            .push("description 超过 1024 字符（Claude Agent Skills 规范建议 <= 1024）".to_string());
    }

    (meta, body)
}

/// 展开 Skill 正文中的目录路径变量（原生 `${SKILL_DIR}` + Claude 兼容别名 `${CLAUDE_SKILL_DIR}`）。
pub fn expand_skill_dir_vars(body: &str, skill_dir: Option<&Path>) -> String {
    let Some(dir) = skill_dir else {
        return body.to_string();
    };
    let dir_str = dir.to_string_lossy();
    body.replace("${SKILL_DIR}", &dir_str)
        .replace("${CLAUDE_SKILL_DIR}", &dir_str)
}

fn first_summary_line(body: &str) -> String {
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
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_SKILL_FILE_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn dir_has_nonempty_subdir(root: &Path, sub: &str) -> bool {
    let p = root.join(sub);
    let Ok(meta) = fs::symlink_metadata(&p) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    fs::read_dir(&p)
        .ok()
        .is_some_and(|mut rd| rd.next().is_some())
}

fn list_relative_files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(base: &Path, cur: &Path, depth: usize, out: &mut Vec<String>) {
        if depth > 4 || out.len() >= MAX_IMPORT_FILES {
            return;
        }
        let Ok(rd) = fs::read_dir(cur) else {
            return;
        };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
        entries.sort();
        for entry in entries {
            let Ok(meta) = fs::symlink_metadata(&entry) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                walk(base, &entry, depth + 1, out);
            } else if meta.is_file()
                && let Ok(rel) = entry.strip_prefix(base)
            {
                let rel_str = rel
                    .components()
                    .filter_map(|c| c.as_os_str().to_str())
                    .collect::<Vec<_>>()
                    .join("/");
                if !rel_str.is_empty() {
                    out.push(rel_str);
                }
            }
        }
    }
    walk(root, root, 0, &mut out);
    out
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// 扫描单个 skills 目录下的 `<name>/SKILL.md` 条目（只读、跳过符号链接）。
pub fn scan_skills_directory(
    dir: &Path,
    origin: SkillOrigin,
) -> Vec<(SkillRecord, String)> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();

    let mut out = Vec::new();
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
        let (mut fm, body) = parse_skill_markdown(&raw);
        let dir_name = entry
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string();
        let name = fm
            .name
            .clone()
            .unwrap_or_else(|| dir_name.clone())
            .trim()
            .trim_start_matches('/')
            .to_string();
        if name.is_empty() {
            continue;
        }
        if !dir_name.is_empty() && !dir_name.eq_ignore_ascii_case(&name) {
            fm.diagnostics.push(format!(
                "目录名 `{dir_name}` 与 frontmatter name `{name}` 不一致"
            ));
        }
        let description = fm
            .description
            .clone()
            .unwrap_or_else(|| first_summary_line(&body));
        let id = format!("{}:{}", origin.as_str(), name.to_ascii_lowercase());
        let capabilities = SkillCapabilities {
            has_scripts: dir_has_nonempty_subdir(&entry, "scripts"),
            has_references: dir_has_nonempty_subdir(&entry, "references"),
            has_assets: dir_has_nonempty_subdir(&entry, "assets"),
            allowed_tools: fm.allowed_tools,
        };
        let scopes = default_skill_scopes(&name, origin);
        out.push((
            SkillRecord {
                id,
                name,
                description,
                version: fm.version,
                license: fm.license,
                compatibility: fm.compatibility,
                argument_hint: fm.argument_hint,
                user_invocable: fm.user_invocable,
                disable_model_invocation: fm.disable_model_invocation,
                origin,
                package_id: fm.package_id,
                enabled: true,
                shadowed_by: None,
                dir_path: Some(entry.display().to_string()),
                skill_md_path: Some(skill_md.display().to_string()),
                capabilities,
                diagnostics: fm.diagnostics,
                deletable: origin == SkillOrigin::EweUser,
                hub_synced: false,
                hub_version: None,
                scopes,
            },
            body,
        ));
    }
    out
}

/// 隔离的 Claude Desktop / Claude Code 只读兼容发现模块。
pub mod claude_compat {
    use super::*;

    /// 只读发现 `$HOME/.claude/skills`（绝不写入或修改 `~/.claude/`）。
    pub fn discover_user_skills() -> Vec<(SkillRecord, String)> {
        let Some(home) = user_home_dir() else {
            return Vec::new();
        };
        scan_skills_directory(&home.join(".claude/skills"), SkillOrigin::ClaudeUser)
    }

    /// 只读发现受信任工作区的 `<cwd>/.claude/skills`。
    pub fn discover_workspace_skills(cwd: &Path) -> Vec<(SkillRecord, String)> {
        scan_skills_directory(&cwd.join(".claude/skills"), SkillOrigin::Workspace)
    }

    /// 判断某条 Skill 是否可由指定后端原生发现（用于避免 L1 Catalog 重复注入）。
    pub fn is_natively_discovered_by_backend(
        record: &SkillRecord,
        profile_id: Option<&str>,
    ) -> bool {
        let Some(prof) = profile_id.map(str::trim) else {
            return false;
        };
        let lower = prof.to_ascii_lowercase();
        let is_claude_backend = lower == "claude" || lower.starts_with("claude-");
        if !is_claude_backend {
            return false;
        }
        match record.origin {
            SkillOrigin::ClaudeUser => true,
            SkillOrigin::Workspace => record
                .skill_md_path
                .as_deref()
                .is_some_and(|p| p.contains("/.claude/skills/") || p.contains("\\.claude\\skills\\")),
            _ => false,
        }
    }
}

/// 校验归档/目录相对路径：拒绝绝对路径、`..` 与空路径。
fn sanitize_relative_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim().replace('\\', "/");
    anyhow::ensure!(!trimmed.is_empty(), "路径为空");
    let path = Path::new(&trimmed);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_str().context("包含非 UTF-8 文件名")?;
                if s.is_empty() || s == "." || s == ".." {
                    bail!("非法路径组件: {trimmed}");
                }
                clean.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("检测到非法越界路径: {trimmed}");
            }
        }
    }
    anyhow::ensure!(!clean.as_os_str().is_empty(), "规范化后路径为空");
    Ok(clean)
}

/// 解析并校验 `.zip` / `.skill` 字节流（兼容 `<skill-name>/SKILL.md` 标准格式与平铺 `SKILL.md` 容错）。
fn extract_validated_zip_entries(
    zip_bytes: &[u8],
    fallback_name_hint: Option<&str>,
) -> Result<(String, Vec<(PathBuf, Vec<u8>)>)> {
    let cursor = Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(cursor).context("无法解析 ZIP 归档文件")?;

    let mut raw_files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut total_bytes: u64 = 0;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .with_context(|| format!("读取 ZIP 条目 #{i} 失败"))?;
        if entry.is_dir() {
            continue;
        }
        let entry_name = entry
            .name()
            .with_context(|| format!("读取 ZIP 条目 #{i} 文件名失败"))?
            .into_owned();
        // 拒绝符号链接（Unix mode 0o120000）
        if let Some(mode) = entry.unix_mode()
            && (mode & 0o170000) == 0o120000
        {
            bail!("安全拒绝：ZIP 归档包含符号链接 `{entry_name}`");
        }
        let rel = sanitize_relative_path(&entry_name)?;
        // 忽略 macOS 打包附带的 __MACOSX / .DS_Store 元数据垃圾文件
        if rel
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .is_some_and(|first| first == "__MACOSX")
            || rel
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == ".DS_Store")
        {
            continue;
        }
        if raw_files.len() >= MAX_IMPORT_FILES {
            bail!("ZIP 归档文件数超过上限（最多 {MAX_IMPORT_FILES} 个文件）");
        }
        let declared_size = entry.size();
        if declared_size > MAX_IMPORT_TOTAL_BYTES {
            bail!("ZIP 单文件体积超出上限");
        }
        let mut buf = Vec::new();
        let mut limited = (&mut entry).take(MAX_IMPORT_TOTAL_BYTES - total_bytes + 1);
        limited
            .read_to_end(&mut buf)
            .with_context(|| format!("解压 `{}` 失败", rel.display()))?;
        total_bytes = total_bytes.saturating_add(buf.len() as u64);
        if total_bytes > MAX_IMPORT_TOTAL_BYTES {
            bail!("ZIP 解压总大小超过上限（{MAX_IMPORT_TOTAL_BYTES} 字节）");
        }
        raw_files.push((rel, buf));
    }

    anyhow::ensure!(!raw_files.is_empty(), "ZIP 归档中没有可用文件");

    // 判定结构：
    // 1. 标准 Claude/Agent Skills 格式：所有文件共享唯一顶层目录 `<dir>/SKILL.md`
    // 2. 宽松容错：根目录直接存在 `SKILL.md`
    let has_root_skill_md = raw_files
        .iter()
        .any(|(p, _)| p.components().count() == 1 && p == Path::new("SKILL.md"));

    let (stripped_files, dir_hint): (Vec<(PathBuf, Vec<u8>)>, Option<String>) =
        if has_root_skill_md {
            (raw_files, fallback_name_hint.map(str::to_string))
        } else {
            let top_dirs: BTreeSet<String> = raw_files
                .iter()
                .filter_map(|(p, _)| {
                    p.components()
                        .next()
                        .and_then(|c| c.as_os_str().to_str())
                        .map(str::to_string)
                })
                .collect();
            if top_dirs.len() != 1 {
                bail!("无效 Skill ZIP：根目录下必须包含单一 `<skill-name>/SKILL.md` 目录或 `SKILL.md`");
            }
            let top = top_dirs.into_iter().next().unwrap();
            let mut stripped = Vec::with_capacity(raw_files.len());
            for (p, bytes) in raw_files {
                let rel = p
                    .strip_prefix(&top)
                    .map_err(|_| anyhow!("ZIP 路径剥离前缀失败"))?
                    .to_path_buf();
                if !rel.as_os_str().is_empty() {
                    stripped.push((rel, bytes));
                }
            }
            (stripped, Some(top))
        };

    let skill_md_bytes = stripped_files
        .iter()
        .find(|(p, _)| p == Path::new("SKILL.md"))
        .map(|(_, b)| b.as_slice())
        .context("归档中缺少必需的 `SKILL.md` 文件")?;
    let skill_md_text =
        std::str::from_utf8(skill_md_bytes).context("`SKILL.md` 必须是合法的 UTF-8 文本")?;
    let (fm, _) = parse_skill_markdown(skill_md_text);
    let candidate = fm
        .name
        .or(dir_hint)
        .or_else(|| fallback_name_hint.map(str::to_string))
        .unwrap_or_default();
    let normalized = normalize_skill_name(&candidate);
    validate_skill_name(&normalized)?;

    Ok((normalized, stripped_files))
}

/// 将指定 Skill 目录打包为兼容 Claude Desktop 的 `.zip`（根结构 `<skill-name>/SKILL.md`）。
pub fn export_skill_dir_to_zip(skill_name: &str, dir: &Path) -> Result<Vec<u8>> {
    let norm = normalize_skill_name(skill_name);
    validate_skill_name(&norm)?;
    let files = list_relative_files(dir);
    anyhow::ensure!(
        files.iter().any(|f| f == "SKILL.md"),
        "目录缺少 SKILL.md: {}",
        dir.display()
    );

    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buf);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for rel in files {
            let full = dir.join(&rel);
            let bytes = fs::read(&full)
                .with_context(|| format!("读取导出文件失败: {}", full.display()))?;
            writer.start_file(format!("{norm}/{rel}"), options)?;
            writer.write_all(&bytes)?;
        }
        writer.finish()?;
    }
    Ok(buf.into_inner())
}

/// 核心 Skill 领域存储：管理策略、本地目录、离线 Hub 镜像与导入/导出。
#[derive(Debug)]
pub struct SkillStore {
    config_dir: PathBuf,
    data_dir: PathBuf,
    dev_defaults: bool,
    policy: SkillPolicy,
    hub_mirror: HubSkillMirrorFile,
}

impl SkillStore {
    pub fn load_or_new(
        config_dir: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
        dev_defaults: bool,
    ) -> Self {
        let config_dir = config_dir.as_ref().to_path_buf();
        let data_dir = data_dir.as_ref().to_path_buf();

        let policy_path = config_dir.join("skills-policy.json");
        let policy = fs::read_to_string(&policy_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<SkillPolicy>(&raw).ok())
            .unwrap_or_default();

        let mirror_path = data_dir.join("skills-hub-mirror.json");
        let hub_mirror = fs::read_to_string(&mirror_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<HubSkillMirrorFile>(&raw).ok())
            .unwrap_or_default();

        Self {
            config_dir,
            data_dir,
            dev_defaults,
            policy,
            hub_mirror,
        }
    }

    pub fn policy(&self) -> &SkillPolicy {
        &self.policy
    }

    pub fn policy_path(&self) -> PathBuf {
        self.config_dir.join("skills-policy.json")
    }

    pub fn managed_skills_dir(&self) -> PathBuf {
        self.config_dir.join("skills")
    }

    pub fn hub_mirror_path(&self) -> PathBuf {
        self.data_dir.join("skills-hub-mirror.json")
    }

    pub fn hub_last_synced_at_ms(&self) -> Option<u64> {
        self.hub_mirror.last_synced_at_ms
    }

    fn save_policy(&self) -> Result<()> {
        let path = self.policy_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&self.policy)?;
        write_atomic(&path, &bytes)
    }

    fn save_hub_mirror(&self) -> Result<()> {
        let path = self.hub_mirror_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&self.hub_mirror)?;
        write_atomic(&path, &bytes)
    }

    pub fn is_enabled(&self, skill_id: &str, project_id: Option<&str>) -> bool {
        if let Some(pid) = project_id
            && let Some(ov) = self.policy.project_overrides.get(pid)
        {
            if ov.disabled_ids.contains(skill_id) {
                return false;
            }
            if ov.enabled_ids.contains(skill_id) {
                return true;
            }
        }
        !self.policy.disabled_ids.contains(skill_id)
    }

    pub fn set_enabled(
        &mut self,
        skill_id: &str,
        enabled: bool,
        project_id: Option<&str>,
    ) -> Result<()> {
        let id = skill_id.trim();
        anyhow::ensure!(!id.is_empty(), "skillId 不能为空");
        if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
            let entry = self
                .policy
                .project_overrides
                .entry(pid.to_string())
                .or_default();
            if enabled {
                entry.disabled_ids.remove(id);
                entry.enabled_ids.insert(id.to_string());
            } else {
                entry.enabled_ids.remove(id);
                entry.disabled_ids.insert(id.to_string());
            }
        } else if enabled {
            self.policy.disabled_ids.remove(id);
        } else {
            self.policy.disabled_ids.insert(id.to_string());
        }
        self.save_policy()
    }

    pub fn update_settings(
        &mut self,
        claude_compat_enabled: Option<bool>,
        auto_catalog_enabled: Option<bool>,
    ) -> Result<()> {
        if let Some(v) = claude_compat_enabled {
            self.policy.claude_compat_enabled = v;
        }
        if let Some(v) = auto_catalog_enabled {
            self.policy.auto_catalog_enabled = v;
        }
        self.save_policy()
    }

    pub fn scopes_for_skill(
        &self,
        skill_id: &str,
        name: &str,
        origin: SkillOrigin,
    ) -> Vec<SessionScope> {
        let lower_name = name.to_ascii_lowercase();
        if let Some(ov) = self
            .policy
            .scope_overrides
            .get(skill_id)
            .or_else(|| self.policy.scope_overrides.get(&lower_name))
        {
            return ov.iter().copied().collect();
        }
        default_skill_scopes(name, origin)
    }

    pub fn set_scopes(
        &mut self,
        skill_id: &str,
        scopes: BTreeSet<SessionScope>,
    ) -> Result<Vec<SessionScope>> {
        let id = skill_id.trim();
        anyhow::ensure!(!id.is_empty(), "skillId 不能为空");
        if scopes.is_empty() {
            self.policy.scope_overrides.remove(id);
        } else {
            self.policy
                .scope_overrides
                .insert(id.to_string(), scopes.clone());
        }
        self.save_policy()?;
        Ok(scopes.into_iter().collect())
    }

    /// 合并所有可用来源（Hub 镜像、Claude 兼容、`~/.agents/skills`、`~/.config/ewe/skills`、受信任工作区），
    /// 计算启停状态与同名覆盖关系（`shadowed_by`）。
    pub fn discover_all(
        &self,
        cwd: Option<&Path>,
        include_workspace: bool,
        project_id: Option<&str>,
    ) -> Vec<(SkillRecord, String)> {
        let mut all: Vec<(SkillRecord, String)> = Vec::new();

        // 1. Hub 同步镜像（含离线缓存）
        for doc in self.hub_mirror.skills.values() {
            let (_, body) = parse_skill_markdown(&doc.raw_skill_md);
            let id = format!("hub:{}", doc.name.to_ascii_lowercase());
            all.push((
                SkillRecord {
                    id,
                    name: doc.name.clone(),
                    description: doc.description.clone(),
                    version: doc.version.clone(),
                    license: doc.license.clone(),
                    compatibility: doc.compatibility.clone(),
                    argument_hint: doc.argument_hint.clone(),
                    user_invocable: doc.user_invocable,
                    disable_model_invocation: doc.disable_model_invocation,
                    origin: SkillOrigin::Hub,
                    package_id: doc.package_id.clone(),
                    enabled: true,
                    shadowed_by: None,
                    dir_path: None,
                    skill_md_path: None,
                    capabilities: doc.capabilities.clone(),
                    diagnostics: Vec::new(),
                    deletable: false,
                    hub_synced: true,
                    hub_version: doc.store_version,
                    scopes: default_skill_scopes(&doc.name, SkillOrigin::Hub),
                },
                body,
            ));
        }

        // 2. Claude 只读兼容目录（可关闭）
        if self.policy.claude_compat_enabled {
            all.extend(claude_compat::discover_user_skills());
        }

        // 3. `$HOME/.agents/skills`
        if let Some(home) = user_home_dir() {
            all.extend(scan_skills_directory(
                &home.join(".agents/skills"),
                SkillOrigin::AgentsUser,
            ));
        }

        // 4. ewe 托管用户目录（`$XDG_CONFIG_HOME/ewe/skills`）
        all.extend(scan_skills_directory(
            &self.managed_skills_dir(),
            SkillOrigin::EweUser,
        ));

        // 5. 受信任工作区
        if include_workspace
            && let Some(ws) = cwd
        {
            if self.policy.claude_compat_enabled {
                all.extend(claude_compat::discover_workspace_skills(ws));
            }
            all.extend(scan_skills_directory(
                &ws.join(".agents/skills"),
                SkillOrigin::Workspace,
            ));
        }

        // 标记 hub_synced（同名已发布到 Hub 的本地托管 Skill 也给出状态标记）
        let hub_versions: BTreeMap<String, Option<u64>> = self
            .hub_mirror
            .skills
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.store_version))
            .collect();

        for (rec, _) in &mut all {
            rec.enabled = self.is_enabled(&rec.id, project_id);
            rec.scopes = self.scopes_for_skill(&rec.id, &rec.name, rec.origin);
            let name_key = rec.name.to_ascii_lowercase();
            if let Some(ver) = hub_versions.get(&name_key) {
                rec.hub_synced = true;
                if rec.hub_version.is_none() {
                    rec.hub_version = *ver;
                }
            }
        }

        // 计算同名覆盖关系：每个 name 取最高优先级的启用项（若全部禁用则取最高优先级项）作为胜出者
        let mut winner_by_name: BTreeMap<String, (u8, bool, String)> = BTreeMap::new();
        for (rec, _) in &all {
            let key = rec.name.to_ascii_lowercase();
            let cand = (rec.origin.priority(), rec.enabled, rec.id.clone());
            match winner_by_name.get(&key) {
                Some((cur_p, cur_en, _)) => {
                    let better = (cand.1 && !*cur_en) || (cand.1 == *cur_en && cand.0 >= *cur_p);
                    if better {
                        winner_by_name.insert(key, cand);
                    }
                }
                None => {
                    winner_by_name.insert(key, cand);
                }
            }
        }

        for (rec, _) in &mut all {
            let key = rec.name.to_ascii_lowercase();
            if let Some((_, _, winner_id)) = winner_by_name.get(&key)
                && winner_id != &rec.id
            {
                rec.shadowed_by = Some(winner_id.clone());
            }
        }

        // 排序：启用且未覆盖优先 -> 名称字典序 -> 来源优先级降序
        all.sort_by(|(a, _), (b, _)| {
            let rank = |r: &SkillRecord| -> u8 {
                if r.enabled && r.shadowed_by.is_none() {
                    0
                } else if r.enabled {
                    1
                } else {
                    2
                }
            };
            rank(a)
                .cmp(&rank(b))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
                .then_with(|| b.origin.priority().cmp(&a.origin.priority()))
        });
        all
    }

    /// 返回当前上下文中实际生效（已启用且未被高优先级同名覆盖）的 Skill 列表。
    pub fn active_skills(
        &self,
        cwd: Option<&Path>,
        include_workspace: bool,
        project_id: Option<&str>,
    ) -> Vec<(SkillRecord, String)> {
        self.discover_all(cwd, include_workspace, project_id)
            .into_iter()
            .filter(|(rec, _)| rec.enabled && rec.shadowed_by.is_none())
            .collect()
    }

    /// 按名称读取当前生效 Skill 的正文（自动展开 `${SKILL_DIR}` / `${CLAUDE_SKILL_DIR}`）。
    pub fn resolve_active_skill_by_name(
        &self,
        cwd: Option<&Path>,
        include_workspace: bool,
        project_id: Option<&str>,
        name: &str,
    ) -> Option<(SkillRecord, String)> {
        let needle = name.trim().trim_start_matches('/').to_ascii_lowercase();
        if needle.is_empty() {
            return None;
        }
        let (rec, body) = self
            .active_skills(cwd, include_workspace, project_id)
            .into_iter()
            .find(|(r, _)| r.name.to_ascii_lowercase() == needle)?;
        let expanded = expand_skill_dir_vars(&body, rec.dir_path.as_deref().map(Path::new));
        Some((rec, expanded))
    }

    /// 生成 L1 渐进式披露索引块（仅包含已启用、允许模型触发、且未被当前后端原生发现的 Skill）。
    pub fn format_l1_catalog_block(
        &self,
        cwd: Option<&Path>,
        include_workspace: bool,
        project_id: Option<&str>,
        profile_id: Option<&str>,
        already_invoked: &[String],
    ) -> Option<String> {
        if !self.policy.auto_catalog_enabled {
            return None;
        }
        let invoked_set: BTreeSet<String> = already_invoked
            .iter()
            .map(|s| s.trim().trim_start_matches('/').to_ascii_lowercase())
            .collect();

        let candidates: Vec<SkillRecord> = self
            .active_skills(cwd, include_workspace, project_id)
            .into_iter()
            .map(|(rec, _)| rec)
            .filter(|rec| !rec.disable_model_invocation)
            .filter(|rec| !invoked_set.contains(&rec.name.to_ascii_lowercase()))
            .filter(|rec| !claude_compat::is_natively_discovered_by_backend(rec, profile_id))
            .take(MAX_L1_CATALOG_SKILLS)
            .collect();

        if candidates.is_empty() {
            return None;
        }

        let mut lines = Vec::with_capacity(candidates.len() + 3);
        lines.push("<available_skills>".to_string());
        lines.push(
            "When a user task matches one of the skills below, read its SKILL.md (if a local path is provided) before proceeding:"
                .to_string(),
        );
        for rec in candidates {
            let desc = rec.description.replace('\n', " ");
            if let Some(path) = rec.skill_md_path {
                lines.push(format!("- {} ({}): {}", rec.name, path, desc));
            } else {
                lines.push(format!("- {} [hub]: {}", rec.name, desc));
            }
        }
        lines.push("</available_skills>".to_string());
        Some(lines.join("\n"))
    }

    /// 查看单条 Skill 的完整原文、正文与目录文件树。
    pub fn inspect(
        &self,
        skill_id: &str,
        cwd: Option<&Path>,
        include_workspace: bool,
        project_id: Option<&str>,
    ) -> Result<SkillInspectResult> {
        let needle = skill_id.trim();
        let (record, body) = self
            .discover_all(cwd, include_workspace, project_id)
            .into_iter()
            .find(|(r, _)| r.id == needle || r.name.eq_ignore_ascii_case(needle))
            .with_context(|| format!("未找到 Skill: {needle}"))?;

        let (raw_content, files) = if record.origin == SkillOrigin::Hub {
            let doc = self
                .hub_mirror
                .skills
                .get(&record.name.to_ascii_lowercase())
                .with_context(|| format!("Hub 镜像缺少 Skill: {}", record.name))?;
            let mut file_list = vec!["SKILL.md".to_string()];
            file_list.extend(doc.extra_files.keys().cloned());
            (doc.raw_skill_md.clone(), file_list)
        } else if let Some(ref md_path) = record.skill_md_path {
            let raw = read_safe_markdown(Path::new(md_path)).unwrap_or_default();
            let files = record
                .dir_path
                .as_deref()
                .map(|d| list_relative_files(Path::new(d)))
                .unwrap_or_default();
            (raw, files)
        } else {
            (body.clone(), Vec::new())
        };

        Ok(SkillInspectResult {
            record,
            raw_content,
            body,
            files,
        })
    }

    /// 从 `.zip` / `.skill` 字节流安全导入到 `$XDG_CONFIG_HOME/ewe/skills/<name>/`。
    pub fn import_zip_bytes(
        &mut self,
        zip_bytes: &[u8],
        file_name_hint: Option<&str>,
        overwrite: bool,
    ) -> Result<SkillRecord> {
        let stem = file_name_hint.and_then(|f| {
            Path::new(f)
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
        let (skill_name, files) = extract_validated_zip_entries(zip_bytes, stem)?;
        self.write_managed_skill_files(&skill_name, &files, overwrite)
    }

    /// 从本机 `.zip` / `.skill` 路径导入。
    pub fn import_zip_path(&mut self, zip_path: &Path, overwrite: bool) -> Result<SkillRecord> {
        let meta = fs::symlink_metadata(zip_path)
            .with_context(|| format!("无法读取 ZIP 文件: {}", zip_path.display()))?;
        anyhow::ensure!(
            !meta.file_type().is_symlink() && meta.is_file(),
            "目标不是普通文件: {}",
            zip_path.display()
        );
        anyhow::ensure!(
            meta.len() <= MAX_IMPORT_TOTAL_BYTES,
            "ZIP 文件超过最大体积限制（{MAX_IMPORT_TOTAL_BYTES} 字节）"
        );
        let bytes = fs::read(zip_path)?;
        let hint = zip_path.file_name().and_then(|s| s.to_str());
        self.import_zip_bytes(&bytes, hint, overwrite)
    }

    /// 从本机目录（包含 `SKILL.md`）复制导入到 ewe 托管目录。
    pub fn import_directory(&mut self, src_dir: &Path, overwrite: bool) -> Result<SkillRecord> {
        let meta = fs::symlink_metadata(src_dir)
            .with_context(|| format!("无法读取目录: {}", src_dir.display()))?;
        anyhow::ensure!(
            !meta.file_type().is_symlink() && meta.is_dir(),
            "目标不是有效目录: {}",
            src_dir.display()
        );
        let skill_md = src_dir.join("SKILL.md");
        let raw_md = read_safe_markdown(&skill_md)
            .with_context(|| format!("目录缺少有效的 SKILL.md: {}", src_dir.display()))?;
        let (fm, _) = parse_skill_markdown(&raw_md);
        let fallback = src_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let name = normalize_skill_name(fm.name.as_deref().unwrap_or(fallback));
        validate_skill_name(&name)?;

        let rel_files = list_relative_files(src_dir);
        anyhow::ensure!(
            rel_files.len() <= MAX_IMPORT_FILES,
            "Skill 文件数量超过上限（最多 {MAX_IMPORT_FILES} 个）"
        );
        let mut files = Vec::with_capacity(rel_files.len());
        let mut total: u64 = 0;
        for rel in rel_files {
            let clean = sanitize_relative_path(&rel)?;
            let full = src_dir.join(&clean);
            let bytes = fs::read(&full)?;
            total = total.saturating_add(bytes.len() as u64);
            anyhow::ensure!(
                total <= MAX_IMPORT_TOTAL_BYTES,
                "Skill 总大小超过上限（{MAX_IMPORT_TOTAL_BYTES} 字节）"
            );
            files.push((clean, bytes));
        }

        self.write_managed_skill_files(&name, &files, overwrite)
    }

    /// 通过表单直接创建/更新一个托管的 `SKILL.md`（适合在 Settings 中快速新建或微调）。
    pub fn create_inline_skill(
        &mut self,
        raw_name: &str,
        description: &str,
        body: &str,
        overwrite: bool,
    ) -> Result<SkillRecord> {
        let name = normalize_skill_name(raw_name);
        validate_skill_name(&name)?;
        let desc = description.trim();
        anyhow::ensure!(!desc.is_empty(), "Skill 描述不能为空");
        let escaped_desc = desc.replace('"', "\\\"");
        let content = format!(
            "---\nname: {name}\ndescription: \"{escaped_desc}\"\n---\n\n{}\n",
            body.trim()
        );
        let files = vec![(PathBuf::from("SKILL.md"), content.into_bytes())];
        self.write_managed_skill_files(&name, &files, overwrite)
    }

    fn write_managed_skill_files(
        &mut self,
        skill_name: &str,
        files: &[(PathBuf, Vec<u8>)],
        overwrite: bool,
    ) -> Result<SkillRecord> {
        validate_skill_name(skill_name)?;
        let root = self.managed_skills_dir();
        fs::create_dir_all(&root)?;
        let dest = root.join(skill_name);
        if dest.exists() {
            if !overwrite {
                bail!("已存在同名托管 Skill `{skill_name}`（如需覆盖请开启 overwrite）");
            }
            fs::remove_dir_all(&dest)?;
        }

        let staging = root.join(format!(".staging-{skill_name}-{}", now_ms()));
        if staging.exists() {
            let _ = fs::remove_dir_all(&staging);
        }
        fs::create_dir_all(&staging)?;

        let write_res: Result<()> = (|| {
            for (rel, bytes) in files {
                let target = staging.join(rel);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&target, bytes)?;
            }
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = fs::remove_dir_all(&staging);
            return Err(err);
        }

        fs::rename(&staging, &dest).with_context(|| {
            let _ = fs::remove_dir_all(&staging);
            format!("落盘 Skill 目录失败: {}", dest.display())
        })?;

        let found = scan_skills_directory(&root, SkillOrigin::EweUser)
            .into_iter()
            .find(|(r, _)| r.name.eq_ignore_ascii_case(skill_name))
            .map(|(r, _)| r)
            .context("导入完成但未能读取到有效 SKILL.md")?;
        Ok(found)
    }

    /// 仅允许删除 ewe 托管目录中的 Skill；外部 `~/.claude/` 与工作区文件只读保护。
    pub fn delete_managed_skill(&mut self, skill_id: &str) -> Result<bool> {
        let needle = skill_id.trim();
        let name = needle
            .strip_prefix("ewe_user:")
            .unwrap_or(needle)
            .trim()
            .to_ascii_lowercase();
        if needle.contains(':') && !needle.starts_with("ewe_user:") {
            bail!("安全限制：仅允许删除 ewe 托管的 Skill，外部来源请使用禁用开关");
        }
        validate_safe_id("skill name", &name)?;
        let target = self.managed_skills_dir().join(&name);
        if !target.exists() {
            return Ok(false);
        }
        let meta = fs::symlink_metadata(&target)?;
        anyhow::ensure!(!meta.file_type().is_symlink() && meta.is_dir(), "非法目标目录");
        fs::remove_dir_all(&target)?;
        self.policy.disabled_ids.remove(&format!("ewe_user:{name}"));
        let _ = self.save_policy();
        Ok(true)
    }

    /// 将指定 Skill 构造为可上传至 Sheepcote Hub `store` 的规范化文档。
    pub fn build_hub_document(
        &self,
        skill_id: &str,
        cwd: Option<&Path>,
        include_workspace: bool,
        project_id: Option<&str>,
    ) -> Result<HubSkillDocument> {
        let inspected = self.inspect(skill_id, cwd, include_workspace, project_id)?;
        let rec = inspected.record;
        let name = normalize_skill_name(&rec.name);
        validate_skill_name(&name)?;

        let mut extra_files = BTreeMap::new();
        let mut total_bytes = inspected.raw_content.len();
        if let Some(ref dir_str) = rec.dir_path {
            let dir = Path::new(dir_str);
            for rel in inspected.files {
                if rel == "SKILL.md" {
                    continue;
                }
                let full = dir.join(&rel);
                if let Ok(bytes) = fs::read(&full)
                    && bytes.len() <= 128 * 1024
                    && total_bytes + bytes.len() <= 768 * 1024
                    && let Ok(text) = String::from_utf8(bytes)
                {
                    total_bytes += text.len();
                    extra_files.insert(rel, text);
                }
            }
        }

        let mut hasher = blake3::Hasher::new();
        hasher.update(inspected.raw_content.as_bytes());
        for (k, v) in &extra_files {
            hasher.update(k.as_bytes());
            hasher.update(&[0]);
            hasher.update(v.as_bytes());
            hasher.update(&[0]);
        }
        let sha256 = hasher.finalize().to_hex().to_string();

        Ok(HubSkillDocument {
            name: name.clone(),
            description: rec.description,
            version: rec.version,
            license: rec.license,
            compatibility: rec.compatibility,
            argument_hint: rec.argument_hint,
            user_invocable: rec.user_invocable,
            disable_model_invocation: rec.disable_model_invocation,
            package_id: rec.package_id,
            capabilities: rec.capabilities,
            raw_skill_md: inspected.raw_content,
            extra_files,
            sha256,
            updated_at_ms: now_ms(),
            store_version: self
                .hub_mirror
                .skills
                .get(&name)
                .and_then(|d| d.store_version),
        })
    }

    pub fn upsert_hub_mirror_doc(&mut self, doc: HubSkillDocument) -> Result<()> {
        let key = doc.name.to_ascii_lowercase();
        self.hub_mirror.skills.insert(key, doc);
        self.hub_mirror.last_synced_at_ms = Some(now_ms());
        self.save_hub_mirror()
    }

    pub fn remove_hub_mirror_doc(&mut self, name: &str) -> Result<bool> {
        let key = name.trim().to_ascii_lowercase();
        let removed = self.hub_mirror.skills.remove(&key).is_some();
        if removed {
            self.hub_mirror.last_synced_at_ms = Some(now_ms());
            self.save_hub_mirror()?;
        }
        Ok(removed)
    }

    pub fn replace_hub_mirror(&mut self, docs: Vec<HubSkillDocument>) -> Result<()> {
        self.hub_mirror.skills.clear();
        for doc in docs {
            self.hub_mirror
                .skills
                .insert(doc.name.to_ascii_lowercase(), doc);
        }
        self.hub_mirror.last_synced_at_ms = Some(now_ms());
        self.save_hub_mirror()
    }

    pub fn is_dev_defaults(&self) -> bool {
        self.dev_defaults
    }
}

/// 从 Sheepcote Hub `store.*` 全量拉取用户技能并刷新本地离线镜像。
pub async fn sync_skills_from_hub(
    bridge: &Arc<dyn Bridge>,
    store: &Arc<Mutex<SkillStore>>,
) -> Result<usize> {
    let list_res = tokio::time::timeout(
        HUB_RPC_TIMEOUT,
        bridge.rpc(
            "store.list",
            json!({
                "namespace": HUB_SKILLS_NAMESPACE,
                "prefix": "skill/",
                "limit": 200,
            }),
        ),
    )
    .await
    .context("拉取 Hub Skill 列表超时")??;

    let items = list_res
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut docs = Vec::with_capacity(items.len());
    for meta in items {
        let Some(key) = meta.get("key").and_then(Value::as_str) else {
            continue;
        };
        let version = meta.get("version").and_then(Value::as_u64);
        let get_res = tokio::time::timeout(
            HUB_RPC_TIMEOUT,
            bridge.rpc(
                "store.get",
                json!({
                    "namespace": HUB_SKILLS_NAMESPACE,
                    "key": key,
                }),
            ),
        )
        .await
        .context("读取 Hub Skill 超时")??;

        let content = get_res
            .get("content_utf8")
            .and_then(Value::as_str)
            .or_else(|| get_res.get("value").and_then(Value::as_str));
        let Some(raw_json) = content else {
            continue;
        };
        if let Ok(mut doc) = serde_json::from_str::<HubSkillDocument>(raw_json) {
            doc.store_version = version
                .or_else(|| get_res.get("meta").and_then(|m| m.get("version")).and_then(Value::as_u64));
            docs.push(doc);
        }
    }

    let count = docs.len();
    store.lock().unwrap().replace_hub_mirror(docs)?;
    Ok(count)
}

/// 将单条 Skill 发布到 Sheepcote Hub `store.put` 并更新本地镜像。
pub async fn publish_skill_to_hub(
    bridge: &Arc<dyn Bridge>,
    store: &Arc<Mutex<SkillStore>>,
    mut doc: HubSkillDocument,
) -> Result<HubSkillDocument> {
    let key = format!("skill/{}", doc.name.to_ascii_lowercase());
    let serialized = serde_json::to_string_pretty(&doc)?;
    let mut params = json!({
        "namespace": HUB_SKILLS_NAMESPACE,
        "key": key,
        "content_utf8": serialized,
    });
    if let Some(ver) = doc.store_version {
        params["expected_version"] = json!(ver);
    }

    let put_res = tokio::time::timeout(HUB_RPC_TIMEOUT, bridge.rpc("store.put", params))
        .await
        .context("发布 Skill 到 Hub 超时")??;

    let next_ver = put_res
        .get("version")
        .and_then(Value::as_u64)
        .or_else(|| {
            put_res
                .get("meta")
                .and_then(|m| m.get("version"))
                .and_then(Value::as_u64)
        });
    doc.store_version = next_ver;
    store.lock().unwrap().upsert_hub_mirror_doc(doc.clone())?;
    Ok(doc)
}

/// 从 Sheepcote Hub 删除指定 Skill 并同步移除本地镜像。
pub async fn remove_skill_from_hub(
    bridge: &Arc<dyn Bridge>,
    store: &Arc<Mutex<SkillStore>>,
    raw_name: &str,
) -> Result<bool> {
    let name = raw_name
        .trim()
        .strip_prefix("hub:")
        .or_else(|| raw_name.trim().strip_prefix("ewe_user:"))
        .unwrap_or(raw_name.trim())
        .to_ascii_lowercase();
    validate_skill_name(&name)?;
    let key = format!("skill/{name}");
    let _ = tokio::time::timeout(
        HUB_RPC_TIMEOUT,
        bridge.rpc(
            "store.delete",
            json!({
                "namespace": HUB_SKILLS_NAMESPACE,
                "key": key,
            }),
        ),
    )
    .await
    .context("从 Hub 删除 Skill 超时")??;

    store.lock().unwrap().remove_hub_mirror_doc(&name)
}

/// 宿主 `v1.skills.*` 能力模块。
pub struct SkillModule {
    skills: Arc<Mutex<SkillStore>>,
    projects: Arc<Mutex<ProjectStore>>,
    trust: Option<Arc<Mutex<ProjectTrustStore>>>,
    bridge: Option<Arc<dyn Bridge>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    on_change: Arc<dyn Fn() + Send + Sync>,
}

impl SkillModule {
    pub fn new(
        skills: Arc<Mutex<SkillStore>>,
        projects: Arc<Mutex<ProjectStore>>,
        trust: Option<Arc<Mutex<ProjectTrustStore>>>,
        bridge: Option<Arc<dyn Bridge>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            skills,
            projects,
            trust,
            bridge,
            snapshots,
            on_change,
        }
    }

    fn resolve_context(
        payload: &Value,
        projects: &Mutex<ProjectStore>,
        dev_defaults: bool,
    ) -> (Option<String>, Option<PathBuf>) {
        let project_id = payload["projectId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let req_cwd = payload["cwd"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let cwd = req_cwd
            .or_else(|| {
                project_id
                    .as_deref()
                    .and_then(|id| projects.lock().unwrap().get(id))
                    .and_then(|p| p.workspace_path.map(PathBuf::from))
            })
            .or_else(|| {
                if dev_defaults {
                    std::env::current_dir().ok()
                } else {
                    None
                }
            });
        (project_id, cwd)
    }

    pub fn publish_snapshot(
        skills: &Mutex<SkillStore>,
        trust: Option<&Arc<Mutex<ProjectTrustStore>>>,
        snapshots: &Mutex<LiveSnapshotStore>,
    ) {
        let guard = skills.lock().unwrap();
        let cwd = if guard.is_dev_defaults() {
            std::env::current_dir().ok()
        } else {
            None
        };
        let (ws_trusted, has_untrusted) = crate::commands::check_workspace_skills_trust(
            cwd.as_deref(),
            guard.is_dev_defaults(),
            trust,
        );
        let items: Vec<SkillRecord> = guard
            .discover_all(cwd.as_deref(), ws_trusted, None)
            .into_iter()
            .map(|(rec, _)| rec)
            .collect();
        let payload = json!({
            "items": items,
            "policy": guard.policy(),
            "managedDir": guard.managed_skills_dir().display().to_string(),
            "hubLastSyncedAtMs": guard.hub_last_synced_at_ms(),
            "untrustedWorkspaceSkills": has_untrusted,
            "devDefaults": guard.is_dev_defaults(),
        });
        drop(guard);
        snapshots.lock().unwrap().publish(topics::SKILLS, payload);
    }
}

impl HostModule for SkillModule {
    fn name(&self) -> &'static str {
        "skills"
    }

    fn register(&self, reg: &mut HostRegistry) {
        // 1. v1.skills.list
        {
            let skills = Arc::clone(&self.skills);
            let projects = Arc::clone(&self.projects);
            let trust = self.trust.clone();
            let bridge = self.bridge.clone();
            reg.register_method(
                host_methods::SKILLS_LIST,
                Arc::new(move |payload| {
                    let skills = Arc::clone(&skills);
                    let projects = Arc::clone(&projects);
                    let trust = trust.clone();
                    let bridge = bridge.clone();
                    Box::pin(async move {
                        let dev_defaults = skills.lock().unwrap().is_dev_defaults();
                        let (project_id, cwd) =
                            Self::resolve_context(&payload, &projects, dev_defaults);
                        let (ws_trusted, has_untrusted) =
                            crate::commands::check_workspace_skills_trust(
                                cwd.as_deref(),
                                dev_defaults,
                                trust.as_ref(),
                            );
                        let filter_scope = payload
                            .get("scope")
                            .and_then(Value::as_str)
                            .and_then(SessionScope::parse);
                        let guard = skills.lock().unwrap();
                        let items: Vec<SkillRecord> = guard
                            .discover_all(cwd.as_deref(), ws_trusted, project_id.as_deref())
                            .into_iter()
                            .map(|(rec, _)| rec)
                            .filter(|rec| {
                                filter_scope.is_none_or(|s| rec.scopes.contains(&s))
                            })
                            .collect();
                        let hub_connected = bridge
                            .as_ref()
                            .is_some_and(|b| b.mode() == crate::bridge::BridgeMode::CloudConnected);
                        Ok(json!({
                            "items": items,
                            "policy": guard.policy(),
                            "managedDir": guard.managed_skills_dir().display().to_string(),
                            "hubNamespace": HUB_SKILLS_NAMESPACE,
                            "hubConnected": hub_connected,
                            "hubLastSyncedAtMs": guard.hub_last_synced_at_ms(),
                            "untrustedWorkspaceSkills": has_untrusted,
                            "devDefaults": dev_defaults,
                        }))
                    })
                }),
            );
        }

        // 2. v1.skills.inspect
        {
            let skills = Arc::clone(&self.skills);
            let projects = Arc::clone(&self.projects);
            let trust = self.trust.clone();
            reg.register_method(
                host_methods::SKILLS_INSPECT,
                Arc::new(move |payload| {
                    let skills = Arc::clone(&skills);
                    let projects = Arc::clone(&projects);
                    let trust = trust.clone();
                    Box::pin(async move {
                        let skill_id = payload["id"]
                            .as_str()
                            .or_else(|| payload["skillId"].as_str())
                            .context("缺少参数 id")?;
                        let dev_defaults = skills.lock().unwrap().is_dev_defaults();
                        let (project_id, cwd) =
                            Self::resolve_context(&payload, &projects, dev_defaults);
                        let (ws_trusted, _) = crate::commands::check_workspace_skills_trust(
                            cwd.as_deref(),
                            dev_defaults,
                            trust.as_ref(),
                        );
                        let res = skills.lock().unwrap().inspect(
                            skill_id,
                            cwd.as_deref(),
                            ws_trusted,
                            project_id.as_deref(),
                        )?;
                        Ok(json!(res))
                    })
                }),
            );
        }

        // 3. v1.skills.set_enabled
        {
            let skills = Arc::clone(&self.skills);
            let trust = self.trust.clone();
            let snapshots = Arc::clone(&self.snapshots);
            let on_change = Arc::clone(&self.on_change);
            reg.register_method(
                host_methods::SKILLS_SET_ENABLED,
                Arc::new(move |payload| {
                    let skills = Arc::clone(&skills);
                    let trust = trust.clone();
                    let snapshots = Arc::clone(&snapshots);
                    let on_change = Arc::clone(&on_change);
                    Box::pin(async move {
                        let skill_id = payload["id"]
                            .as_str()
                            .or_else(|| payload["skillId"].as_str())
                            .context("缺少参数 id")?;
                        let enabled = payload["enabled"]
                            .as_bool()
                            .context("缺少布尔参数 enabled")?;
                        let project_id = payload["projectId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        skills
                            .lock()
                            .unwrap()
                            .set_enabled(skill_id, enabled, project_id)?;
                        Self::publish_snapshot(&skills, trust.as_ref(), &snapshots);
                        on_change();
                        Ok(json!({ "ok": true, "id": skill_id, "enabled": enabled }))
                    })
                }),
            );
        }

        // 3b. v1.skills.set_scopes（仅写入 skills-policy.json，绝不修改 SKILL.md）
        {
            let skills = Arc::clone(&self.skills);
            let trust = self.trust.clone();
            let snapshots = Arc::clone(&self.snapshots);
            let on_change = Arc::clone(&self.on_change);
            reg.register_method(
                host_methods::SKILLS_SET_SCOPES,
                Arc::new(move |payload| {
                    let skills = Arc::clone(&skills);
                    let trust = trust.clone();
                    let snapshots = Arc::clone(&snapshots);
                    let on_change = Arc::clone(&on_change);
                    Box::pin(async move {
                        let skill_id = payload["id"]
                            .as_str()
                            .or_else(|| payload["skillId"].as_str())
                            .context("缺少参数 id")?;
                        let scopes: BTreeSet<SessionScope> = payload["scopes"]
                            .as_array()
                            .context("缺少数组参数 scopes")?
                            .iter()
                            .filter_map(Value::as_str)
                            .filter_map(SessionScope::parse)
                            .collect();
                        let saved = skills.lock().unwrap().set_scopes(skill_id, scopes)?;
                        Self::publish_snapshot(&skills, trust.as_ref(), &snapshots);
                        on_change();
                        Ok(json!({ "ok": true, "id": skill_id, "scopes": saved }))
                    })
                }),
            );
        }

        // 4. v1.skills.set_settings
        {
            let skills = Arc::clone(&self.skills);
            let trust = self.trust.clone();
            let snapshots = Arc::clone(&self.snapshots);
            let on_change = Arc::clone(&self.on_change);
            reg.register_method(
                host_methods::SKILLS_SET_SETTINGS,
                Arc::new(move |payload| {
                    let skills = Arc::clone(&skills);
                    let trust = trust.clone();
                    let snapshots = Arc::clone(&snapshots);
                    let on_change = Arc::clone(&on_change);
                    Box::pin(async move {
                        let claude_compat = payload["claudeCompatEnabled"].as_bool();
                        let auto_catalog = payload["autoCatalogEnabled"].as_bool();
                        skills
                            .lock()
                            .unwrap()
                            .update_settings(claude_compat, auto_catalog)?;
                        let policy = skills.lock().unwrap().policy().clone();
                        Self::publish_snapshot(&skills, trust.as_ref(), &snapshots);
                        on_change();
                        Ok(json!({ "ok": true, "policy": policy }))
                    })
                }),
            );
        }

        // 5. v1.skills.import
        {
            let skills = Arc::clone(&self.skills);
            let trust = self.trust.clone();
            let snapshots = Arc::clone(&self.snapshots);
            let on_change = Arc::clone(&self.on_change);
            reg.register_method(
                host_methods::SKILLS_IMPORT,
                Arc::new(move |payload| {
                    let skills = Arc::clone(&skills);
                    let trust = trust.clone();
                    let snapshots = Arc::clone(&snapshots);
                    let on_change = Arc::clone(&on_change);
                    Box::pin(async move {
                        let kind = payload["kind"].as_str().unwrap_or("zip_path").trim();
                        let overwrite = payload["overwrite"].as_bool().unwrap_or(false);
                        let record = match kind {
                            "zip_path" | "zip" => {
                                let raw_path = payload["path"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .context("缺少参数 path")?;
                                skills
                                    .lock()
                                    .unwrap()
                                    .import_zip_path(Path::new(raw_path), overwrite)?
                            }
                            "zip_base64" => {
                                let b64 = payload["archiveBase64"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .context("缺少参数 archiveBase64")?;
                                let bytes = base64::engine::general_purpose::STANDARD
                                    .decode(b64)
                                    .context("archiveBase64 解码失败")?;
                                let hint = payload["fileName"].as_str();
                                skills
                                    .lock()
                                    .unwrap()
                                    .import_zip_bytes(&bytes, hint, overwrite)?
                            }
                            "dir" | "directory" => {
                                let raw_path = payload["path"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .context("缺少参数 path")?;
                                skills
                                    .lock()
                                    .unwrap()
                                    .import_directory(Path::new(raw_path), overwrite)?
                            }
                            "inline" => {
                                let name = payload["name"]
                                    .as_str()
                                    .context("缺少参数 name")?;
                                let description = payload["description"]
                                    .as_str()
                                    .context("缺少参数 description")?;
                                let body = payload["body"].as_str().unwrap_or("");
                                skills.lock().unwrap().create_inline_skill(
                                    name,
                                    description,
                                    body,
                                    overwrite,
                                )?
                            }
                            other => bail!("不支持的导入类型: {other}"),
                        };
                        Self::publish_snapshot(&skills, trust.as_ref(), &snapshots);
                        on_change();
                        Ok(json!({ "ok": true, "skill": record }))
                    })
                }),
            );
        }

        // 6. v1.skills.delete
        {
            let skills = Arc::clone(&self.skills);
            let trust = self.trust.clone();
            let snapshots = Arc::clone(&self.snapshots);
            let on_change = Arc::clone(&self.on_change);
            reg.register_method(
                host_methods::SKILLS_DELETE,
                Arc::new(move |payload| {
                    let skills = Arc::clone(&skills);
                    let trust = trust.clone();
                    let snapshots = Arc::clone(&snapshots);
                    let on_change = Arc::clone(&on_change);
                    Box::pin(async move {
                        let skill_id = payload["id"]
                            .as_str()
                            .or_else(|| payload["skillId"].as_str())
                            .context("缺少参数 id")?;
                        let deleted = skills.lock().unwrap().delete_managed_skill(skill_id)?;
                        Self::publish_snapshot(&skills, trust.as_ref(), &snapshots);
                        on_change();
                        Ok(json!({ "ok": true, "deleted": deleted }))
                    })
                }),
            );
        }

        // 7. v1.skills.hub_sync
        {
            let skills = Arc::clone(&self.skills);
            let trust = self.trust.clone();
            let bridge = self.bridge.clone();
            let snapshots = Arc::clone(&self.snapshots);
            let on_change = Arc::clone(&self.on_change);
            reg.register_method(
                host_methods::SKILLS_HUB_SYNC,
                Arc::new(move |_payload| {
                    let skills = Arc::clone(&skills);
                    let trust = trust.clone();
                    let bridge = bridge.clone();
                    let snapshots = Arc::clone(&snapshots);
                    let on_change = Arc::clone(&on_change);
                    Box::pin(async move {
                        let Some(br) = bridge else {
                            bail!("当前未启用 Sheepcote Bridge，无法同步 Hub");
                        };
                        let count = sync_skills_from_hub(&br, &skills).await?;
                        Self::publish_snapshot(&skills, trust.as_ref(), &snapshots);
                        on_change();
                        Ok(json!({ "ok": true, "count": count }))
                    })
                }),
            );
        }

        // 8. v1.skills.hub_publish
        {
            let skills = Arc::clone(&self.skills);
            let projects = Arc::clone(&self.projects);
            let trust = self.trust.clone();
            let bridge = self.bridge.clone();
            let snapshots = Arc::clone(&self.snapshots);
            let on_change = Arc::clone(&self.on_change);
            reg.register_method(
                host_methods::SKILLS_HUB_PUBLISH,
                Arc::new(move |payload| {
                    let skills = Arc::clone(&skills);
                    let projects = Arc::clone(&projects);
                    let trust = trust.clone();
                    let bridge = bridge.clone();
                    let snapshots = Arc::clone(&snapshots);
                    let on_change = Arc::clone(&on_change);
                    Box::pin(async move {
                        let Some(br) = bridge else {
                            bail!("当前未启用 Sheepcote Bridge，无法发布到 Hub");
                        };
                        let skill_id = payload["id"]
                            .as_str()
                            .or_else(|| payload["skillId"].as_str())
                            .context("缺少参数 id")?;
                        let dev_defaults = skills.lock().unwrap().is_dev_defaults();
                        let (project_id, cwd) =
                            Self::resolve_context(&payload, &projects, dev_defaults);
                        let (ws_trusted, _) = crate::commands::check_workspace_skills_trust(
                            cwd.as_deref(),
                            dev_defaults,
                            trust.as_ref(),
                        );
                        let doc = skills.lock().unwrap().build_hub_document(
                            skill_id,
                            cwd.as_deref(),
                            ws_trusted,
                            project_id.as_deref(),
                        )?;
                        let published = publish_skill_to_hub(&br, &skills, doc).await?;
                        Self::publish_snapshot(&skills, trust.as_ref(), &snapshots);
                        on_change();
                        Ok(json!({
                            "ok": true,
                            "name": published.name,
                            "version": published.store_version,
                            "sha256": published.sha256,
                        }))
                    })
                }),
            );
        }

        // 9. v1.skills.hub_remove
        {
            let skills = Arc::clone(&self.skills);
            let trust = self.trust.clone();
            let bridge = self.bridge.clone();
            let snapshots = Arc::clone(&self.snapshots);
            let on_change = Arc::clone(&self.on_change);
            reg.register_method(
                host_methods::SKILLS_HUB_REMOVE,
                Arc::new(move |payload| {
                    let skills = Arc::clone(&skills);
                    let trust = trust.clone();
                    let bridge = bridge.clone();
                    let snapshots = Arc::clone(&snapshots);
                    let on_change = Arc::clone(&on_change);
                    Box::pin(async move {
                        let Some(br) = bridge else {
                            bail!("当前未启用 Sheepcote Bridge，无法操作 Hub");
                        };
                        let skill_id = payload["id"]
                            .as_str()
                            .or_else(|| payload["skillId"].as_str())
                            .or_else(|| payload["name"].as_str())
                            .context("缺少参数 id")?;
                        let removed = remove_skill_from_hub(&br, &skills, skill_id).await?;
                        Self::publish_snapshot(&skills, trust.as_ref(), &snapshots);
                        on_change();
                        Ok(json!({ "ok": true, "removed": removed }))
                    })
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ewe-skills-test-{prefix}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let opt = zip::write::SimpleFileOptions::default();
            for (name, data) in entries {
                w.start_file(*name, opt).unwrap();
                w.write_all(data).unwrap();
            }
            w.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn parses_skill_frontmatter_and_expands_dir_variables() {
        let raw = "---\nname: log-analyzer\ndescription: Parse crash logs.\nversion: 1.2.0\nallowed-tools: Read Bash\nargument-hint: \"<path>\"\n---\nRun python3 ${CLAUDE_SKILL_DIR}/scripts/run.py and ${SKILL_DIR}/scripts/check.py\n";
        let (fm, body) = parse_skill_markdown(raw);
        assert_eq!(fm.name.as_deref(), Some("log-analyzer"));
        assert_eq!(fm.description.as_deref(), Some("Parse crash logs."));
        assert_eq!(fm.version.as_deref(), Some("1.2.0"));
        assert_eq!(fm.allowed_tools, vec!["Read", "Bash"]);
        assert_eq!(fm.argument_hint.as_deref(), Some("<path>"));
        assert!(fm.user_invocable);
        assert!(!fm.disable_model_invocation);

        let expanded = expand_skill_dir_vars(&body, Some(Path::new("/opt/skills/log-analyzer")));
        assert!(expanded.contains("/opt/skills/log-analyzer/scripts/run.py"));
        assert!(expanded.contains("/opt/skills/log-analyzer/scripts/check.py"));
    }

    #[test]
    fn imports_claude_zip_rejects_zip_slip_and_exports_roundtrip() {
        let cfg = temp_dir("cfg");
        let data = temp_dir("data");
        let mut store = SkillStore::load_or_new(&cfg, &data, false);

        // 1. 拒绝路径穿越
        let evil = make_zip(&[("../escape/SKILL.md", b"---\nname: evil\ndescription: bad\n---\n")]);
        assert!(store.import_zip_bytes(&evil, Some("evil.zip"), false).is_err());

        // 2. 标准 Claude Desktop ZIP（<skill-name>/SKILL.md + scripts/）
        let good = make_zip(&[
            (
                "pdf-helper/SKILL.md",
                b"---\nname: pdf-helper\ndescription: Extract PDF tables.\n---\nUse ${CLAUDE_SKILL_DIR}/scripts/extract.py\n",
            ),
            ("pdf-helper/scripts/extract.py", b"print('ok')\n"),
        ]);
        let imported = store
            .import_zip_bytes(&good, Some("pdf-helper.zip"), false)
            .expect("valid claude zip should import");
        assert_eq!(imported.name, "pdf-helper");
        assert_eq!(imported.origin, SkillOrigin::EweUser);
        assert!(imported.capabilities.has_scripts);
        assert!(imported.deletable);

        // 3. 导出为 Claude 兼容 ZIP 并验证根结构
        let exported = export_skill_dir_to_zip(
            &imported.name,
            Path::new(imported.dir_path.as_deref().unwrap()),
        )
        .unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(exported)).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        assert!(names.contains(&"pdf-helper/SKILL.md".to_string()));
        assert!(names.contains(&"pdf-helper/scripts/extract.py".to_string()));

        // 4. 策略禁用生效且持久化
        store.set_enabled(&imported.id, false, None).unwrap();
        let reloaded = SkillStore::load_or_new(&cfg, &data, false);
        assert!(!reloaded.is_enabled(&imported.id, None));
        assert!(reloaded.active_skills(None, false, None).iter().all(|(r, _)| r.id != imported.id));

        let _ = fs::remove_dir_all(&cfg);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn generates_l1_catalog_and_deduplicates_native_claude_skills() {
        let cfg = temp_dir("l1-cfg");
        let data = temp_dir("l1-data");
        let ws = temp_dir("l1-ws");
        fs::create_dir_all(ws.join(".claude/skills/native-only")).unwrap();
        fs::write(
            ws.join(".claude/skills/native-only/SKILL.md"),
            "---\nname: native-only\ndescription: Claude native ws skill\n---\nBody\n",
        )
        .unwrap();

        let mut store = SkillStore::load_or_new(&cfg, &data, false);
        store
            .create_inline_skill("ewe-custom", "Managed by ewe", "Follow steps.", false)
            .unwrap();

        // 对 Claude 后端，跳过工作区 .claude/skills 里的 native-only，保留 ewe-custom
        let claude_block = store
            .format_l1_catalog_block(Some(&ws), true, None, Some("claude"), &[])
            .unwrap();
        assert!(claude_block.contains("ewe-custom"));
        assert!(!claude_block.contains("native-only"));

        // 对 Codex 后端，两者都会注入 L1 Catalog
        let codex_block = store
            .format_l1_catalog_block(Some(&ws), true, None, Some("codex"), &[])
            .unwrap();
        assert!(codex_block.contains("ewe-custom"));
        assert!(codex_block.contains("native-only"));

        let _ = fs::remove_dir_all(&cfg);
        let _ = fs::remove_dir_all(&data);
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn refuses_deleting_external_claude_skill_and_allows_hub_mirror_fallback() {
        let cfg = temp_dir("del-cfg");
        let data = temp_dir("del-data");
        let mut store = SkillStore::load_or_new(&cfg, &data, false);
        assert!(store.delete_managed_skill("claude_user:foo").is_err());

        store
            .upsert_hub_mirror_doc(HubSkillDocument {
                name: "team-release".into(),
                description: "Release checklist".into(),
                version: Some("1.0.0".into()),
                license: None,
                compatibility: None,
                argument_hint: None,
                user_invocable: true,
                disable_model_invocation: false,
                package_id: None,
                capabilities: SkillCapabilities::default(),
                raw_skill_md: "---\nname: team-release\ndescription: Release checklist\n---\nStep 1\n"
                    .into(),
                extra_files: BTreeMap::new(),
                sha256: "abc".into(),
                updated_at_ms: 1,
                store_version: Some(3),
            })
            .unwrap();

        let reloaded = SkillStore::load_or_new(&cfg, &data, false);
        let resolved = reloaded
            .resolve_active_skill_by_name(None, false, None, "team-release")
            .expect("hub mirrored skill should resolve offline");
        assert_eq!(resolved.0.origin, SkillOrigin::Hub);
        assert_eq!(resolved.0.hub_version, Some(3));
        assert_eq!(resolved.1, "Step 1");

        let _ = fs::remove_dir_all(&cfg);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn scope_overrides_persist_in_policy_without_modifying_skill_md() {
        let cfg = temp_dir("scope-cfg");
        let data = temp_dir("scope-data");
        let ws = temp_dir("scope-ws");
        let skill_dir = ws.join(".agents/skills/ui-spec");
        fs::create_dir_all(&skill_dir).unwrap();
        let raw_md = "---\nname: ui-spec\ndescription: Single-tree UI spec\n---\nUse theme().\n";
        fs::write(skill_dir.join("SKILL.md"), raw_md).unwrap();

        let mut store = SkillStore::load_or_new(&cfg, &data, false);
        let initial = store.discover_all(Some(&ws), true, None);
        let ui_rec = initial.iter().find(|(r, _)| r.name == "ui-spec").unwrap();
        assert_eq!(ui_rec.0.scopes, vec![SessionScope::Ewe]);

        // Override scopes via skills-policy.json (Chat + Code + Ewe)
        let mut custom = BTreeSet::new();
        custom.insert(SessionScope::Chat);
        custom.insert(SessionScope::Code);
        store.set_scopes(&ui_rec.0.id, custom).unwrap();

        // Reload and verify SKILL.md was untouched while scopes persisted
        let reloaded = SkillStore::load_or_new(&cfg, &data, false);
        let after = reloaded.discover_all(Some(&ws), true, None);
        let ui_after = after.iter().find(|(r, _)| r.name == "ui-spec").unwrap();
        assert_eq!(ui_after.0.scopes, vec![SessionScope::Chat, SessionScope::Code]);
        assert_eq!(fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(), raw_md);

        let _ = fs::remove_dir_all(&cfg);
        let _ = fs::remove_dir_all(&data);
        let _ = fs::remove_dir_all(&ws);
    }
}
