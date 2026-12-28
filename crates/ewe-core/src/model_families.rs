//! Model Families（模型家族别名映射）配置存储、四层合并、两源目录缓存与正则解析器。
//!
//! 职责边界：
//! - 统一管理 Builtin / User / Workspace（受信任项目 `.agents/settings.json`） / Project Override 四层合并；
//! - 通过共享写锁 `SettingsFileLock` 与 `patch_settings_json_atomic` 协同 `ewe-shell` 安全读写 `settings.json`，
//!   并在 `--dev-defaults` 下重定向至 `state_dir/dev-settings.json` 避免污染仓库 `defaults/settings.json`；
//! - 维护按 `(machine_key, profile_id)` 索引的 `ModelCatalogStore`（融合 `agent.profile_list` 与会话事件学习）；
//! - 提供精确 + 正则模糊匹配（带缓存与大小上限）、双日期格式 `latest` 版本排序、跨 Profile 回退与安全 Effort 裁剪；
//! - 注册 `v1.model_families.{list,upsert,reset,delete}` RPC，并同步刷新子代理共享解析快照。

use crate::{
    agent::{AgentEffortOption, AgentModelOption},
    bot::BotStore,
    copy_store::write_atomic,
    host::{HostModule, HostRegistry, host_methods},
    project::ProjectStore,
    snapshot::{LiveSnapshotStore, topics},
    trust::ProjectTrustStore,
};
use anyhow::{Context, Result, bail};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// 跨模块共享的 `settings.json` 写入互斥锁（由 `ewe-shell` 与 `ModelFamilyStore` 共用）。
pub type SettingsFileLock = Arc<Mutex<()>>;

/// 创建一个新的 `settings.json` 共享写锁。
pub fn new_settings_file_lock() -> SettingsFileLock {
    Arc::new(Mutex::new(()))
}

/// 持锁执行 Read-Modify-Write 原子修改 `settings.json`：
/// 保留文件中所有未知字段，仅更新闭包中显式改动的顶层键。
/// 仅在文件不存在（`NotFound`）时按空对象初始化；遇到读取错误、JSON 语法错误或非对象根节点一律报错，
/// 避免静默覆盖丢失用户配置。
pub fn patch_settings_json_atomic<F>(
    path: &Path,
    lock: &SettingsFileLock,
    mutate: F,
) -> Result<()>
where
    F: FnOnce(&mut Map<String, Value>),
{
    let _guard = lock.lock().unwrap();
    let mut root: Map<String, Value> = match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => map,
            Ok(_) => bail!(
                "设置文件 {} 根节点不是 JSON 对象，已中止覆写",
                path.display()
            ),
            Err(err) => bail!(
                "解析设置文件 {} 失败，已中止覆写以避免丢失配置: {err}",
                path.display()
            ),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(err) => {
            return Err(err).with_context(|| {
                format!("读取设置文件 {} 失败，已中止覆写", path.display())
            });
        }
    };
    mutate(&mut root);
    let body = serde_json::to_vec_pretty(&Value::Object(root))?;
    write_atomic(path, &body)?;
    Ok(())
}

/// 内置家族固定展示顺序。
pub const BUILTIN_FAMILY_IDS: &[&str] = &[
    "default",
    "coordinator",
    "fast",
    "coding",
    "design",
    "review",
    "tiny",
];

pub fn is_builtin_family(id: &str) -> bool {
    BUILTIN_FAMILY_IDS.contains(&id)
}

/// 校验家族 ID 规范：`^[a-z0-9][a-z0-9_-]{0,31}$`。
pub fn validate_family_id(raw: &str) -> Result<String> {
    let id = raw.trim();
    if id.is_empty() || id.len() > 32 {
        bail!("家族 ID 长度必须在 1..=32 个字符之间");
    }
    let bytes = id.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        bail!("家族 ID 必须以小写字母或数字开头: `{id}`");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        bail!("家族 ID 仅允许小写字母、数字、`-` 和 `_`: `{id}`");
    }
    Ok(id.to_string())
}

pub fn display_family_name(family_id: &str) -> String {
    match family_id {
        "default" => "Default".to_string(),
        "coordinator" => "Coordinator".to_string(),
        "fast" => "Fast".to_string(),
        "coding" => "Coding".to_string(),
        "design" => "Design".to_string(),
        "review" => "Review".to_string(),
        "tiny" => "Tiny".to_string(),
        other => other
            .split(['-', '_'])
            .filter(|s| !s.is_empty())
            .map(|part| {
                let mut chars = part.chars();
                match chars.next() {
                    Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ModelSelectStrategy {
    #[default]
    First,
    Latest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum FallbackRule {
    Pattern(String),
    Targeted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
}

impl FallbackRule {
    pub fn profile(&self) -> Option<&str> {
        match self {
            Self::Pattern(_) => None,
            Self::Targeted { profile, .. } => profile.as_deref(),
        }
    }

    pub fn model(&self) -> &str {
        match self {
            Self::Pattern(s) => s.as_str(),
            Self::Targeted { model, .. } => model.as_str(),
        }
    }

    pub fn effort(&self) -> Option<&str> {
        match self {
            Self::Pattern(_) => None,
            Self::Targeted { effort, .. } => effort.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelFamilySpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<FallbackRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select: Option<ModelSelectStrategy>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// 字段级覆盖结构（用于从 JSON 解析各层差异并保留未声明字段的继承语义）。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelFamilyPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallbacks: Option<Vec<FallbackRule>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select: Option<ModelSelectStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Value>,
}

impl ModelFamilyPatch {
    pub fn is_empty(&self) -> bool {
        self.profile.is_none()
            && self.model.is_none()
            && self.effort.is_none()
            && self.fallbacks.is_none()
            && self.select.is_none()
            && self.hidden.is_none()
            && self.color.is_none()
            && self.description.is_none()
    }

    pub fn from_spec(spec: &ModelFamilySpec) -> Self {
        Self {
            profile: spec.profile.as_ref().map(|s| json!(s)),
            model: spec.model.as_ref().map(|s| json!(s)),
            effort: spec.effort.as_ref().map(|s| json!(s)),
            fallbacks: (!spec.fallbacks.is_empty()).then(|| spec.fallbacks.clone()),
            select: spec.select,
            hidden: spec.hidden.then_some(true),
            color: spec.color.as_ref().map(|s| json!(s)),
            description: spec.description.as_ref().map(|s| json!(s)),
        }
    }

    /// 计算 `desired` 相对于 `base` 的最小差异补丁（用于项目覆盖层保存）。
    pub fn diff(base: &ModelFamilySpec, desired: &ModelFamilySpec) -> Self {
        let mut out = Self::default();
        if desired.profile != base.profile {
            out.profile = Some(match &desired.profile {
                Some(v) => json!(v),
                None => Value::Null,
            });
        }
        if desired.model != base.model {
            out.model = Some(match &desired.model {
                Some(v) => json!(v),
                None => Value::Null,
            });
        }
        if desired.effort != base.effort {
            out.effort = Some(match &desired.effort {
                Some(v) => json!(v),
                None => Value::Null,
            });
        }
        if desired.fallbacks != base.fallbacks {
            out.fallbacks = Some(desired.fallbacks.clone());
        }
        if desired.select != base.select {
            out.select = Some(desired.select.unwrap_or_default());
        }
        if desired.hidden != base.hidden {
            out.hidden = Some(desired.hidden);
        }
        if desired.color != base.color {
            out.color = Some(match &desired.color {
                Some(v) => json!(v),
                None => Value::Null,
            });
        }
        if desired.description != base.description {
            out.description = Some(match &desired.description {
                Some(v) => json!(v),
                None => Value::Null,
            });
        }
        out
    }

    pub fn apply_to(&self, target: &mut ModelFamilySpec) {
        if let Some(ref v) = self.profile {
            target.profile = opt_non_empty_str(v);
        }
        if let Some(ref v) = self.model {
            target.model = opt_non_empty_str(v);
        }
        if let Some(ref v) = self.effort {
            target.effort = opt_non_empty_str(v);
        }
        if let Some(ref fb) = self.fallbacks {
            target.fallbacks = fb.clone();
        }
        if let Some(sel) = self.select {
            target.select = Some(sel);
        }
        if let Some(h) = self.hidden {
            target.hidden = h;
        }
        if let Some(ref v) = self.color {
            target.color = opt_non_empty_str(v);
        }
        if let Some(ref v) = self.description {
            target.description = opt_non_empty_str(v);
        }
    }
}

fn opt_non_empty_str(val: &Value) -> Option<String> {
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum FamilyLayerSource {
    Builtin,
    User,
    Workspace,
    Project,
}

/// 写入消息元信息、Inspector 与子代理上下文的路由解析溯源。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedModelProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_rule: Option<String>,
    #[serde(default)]
    pub fell_back: bool,
    #[serde(default)]
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 前端对话选择器与 Settings 面板共用的家族视图项。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationFamilyOption {
    pub family_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub available: bool,
    pub fell_back: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub hidden: bool,
    pub source: FamilyLayerSource,
    pub is_builtin: bool,
    #[serde(default)]
    pub used_by_bots: Vec<String>,
    pub spec: ModelFamilySpec,
}

/// 内置 8 个默认家族骨架（编译期常驻，不依赖用户 `settings.json` 种子下发）。
pub fn builtin_model_families() -> BTreeMap<String, ModelFamilySpec> {
    let mut map = BTreeMap::new();
    map.insert(
        "default".to_string(),
        ModelFamilySpec {
            profile: None,
            model: None,
            effort: Some("medium".to_string()),
            fallbacks: Vec::new(),
            select: Some(ModelSelectStrategy::First),
            hidden: false,
            color: Some("#6366f1".to_string()),
            description: Some("For complex work and everyday tasks".to_string()),
        },
    );
    map.insert(
        "ewe".to_string(),
        ModelFamilySpec {
            profile: None,
            model: None,
            effort: Some("medium".to_string()),
            fallbacks: Vec::new(),
            select: Some(ModelSelectStrategy::First),
            hidden: false,
            color: Some("#f97316".to_string()),
            description: Some("Default agent backend & model for @ewe Studio orchestrator".to_string()),
        },
    );
    map.insert(
        "coordinator".to_string(),
        ModelFamilySpec {
            profile: None,
            model: Some("/opus|o3|gpt-5|gemini-2\\.5-pro/i".to_string()),
            effort: Some("high".to_string()),
            fallbacks: vec![FallbackRule::Pattern("/sonnet|pro|codex/i".to_string())],
            select: Some(ModelSelectStrategy::First),
            hidden: false,
            color: Some("#8b5cf6".to_string()),
            description: Some("Task planning, architecture & orchestration".to_string()),
        },
    );
    map.insert(
        "fast".to_string(),
        ModelFamilySpec {
            profile: None,
            model: Some("/haiku|flash|mini|nano/i".to_string()),
            effort: Some("low".to_string()),
            fallbacks: vec![FallbackRule::Pattern("/sonnet/i".to_string())],
            select: Some(ModelSelectStrategy::First),
            hidden: false,
            color: Some("#10b981".to_string()),
            description: Some("Most efficient for simpler tasks & exploration".to_string()),
        },
    );
    map.insert(
        "coding".to_string(),
        ModelFamilySpec {
            profile: None,
            model: Some("/sonnet|codex|gpt-5/i".to_string()),
            effort: Some("high".to_string()),
            fallbacks: vec![FallbackRule::Pattern("/opus|pro/i".to_string())],
            select: Some(ModelSelectStrategy::First),
            hidden: false,
            color: Some("#3b82f6".to_string()),
            description: Some("Code implementation, refactoring & fixes".to_string()),
        },
    );
    map.insert(
        "design".to_string(),
        ModelFamilySpec {
            profile: None,
            model: Some("/sonnet|opus|gemini-2\\.5-pro/i".to_string()),
            effort: Some("medium".to_string()),
            fallbacks: vec![FallbackRule::Pattern("/gpt-5/i".to_string())],
            select: Some(ModelSelectStrategy::First),
            hidden: false,
            color: Some("#ec4899".to_string()),
            description: Some("UI, interaction & visual architecture".to_string()),
        },
    );
    map.insert(
        "review".to_string(),
        ModelFamilySpec {
            profile: None,
            model: Some("/opus|o3|codex|sonnet/i".to_string()),
            effort: Some("high".to_string()),
            fallbacks: vec![FallbackRule::Pattern("/pro|gpt-5/i".to_string())],
            select: Some(ModelSelectStrategy::First),
            hidden: false,
            color: Some("#f59e0b".to_string()),
            description: Some("Independent code review & verification".to_string()),
        },
    );
    map.insert(
        "tiny".to_string(),
        ModelFamilySpec {
            profile: None,
            model: Some("/haiku|flash-lite|nano|mini/i".to_string()),
            effort: Some("low".to_string()),
            fallbacks: vec![FallbackRule::Pattern("/flash|sonnet/i".to_string())],
            select: Some(ModelSelectStrategy::First),
            hidden: false,
            color: Some("#64748b".to_string()),
            description: Some("Lightweight summaries, titles & helper jobs".to_string()),
        },
    );
    map
}

// ---------------------------------------------------------------------------
// 两源模型与 Effort 目录缓存（ModelCatalogStore）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileCatalogEntry {
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_status: Option<String>,
    #[serde(default)]
    pub available_models: Vec<AgentModelOption>,
    #[serde(default)]
    pub available_efforts: Vec<AgentEffortOption>,
    #[serde(default)]
    pub updated_at: u64,
}

impl ProfileCatalogEntry {
    pub fn is_usable(&self) -> bool {
        self.available && self.auth_status.as_deref() != Some("missing_credentials")
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedCatalogFile {
    #[serde(default)]
    entries: BTreeMap<String, BTreeMap<String, ProfileCatalogEntry>>,
}

#[derive(Debug, Default)]
pub struct ModelCatalogStore {
    cache_path: Option<PathBuf>,
    local_machine_id: Option<String>,
    /// `machine_key ("local" 或远端 machine_id) -> (profile_id -> ProfileCatalogEntry)`
    entries: BTreeMap<String, BTreeMap<String, ProfileCatalogEntry>>,
}

impl ModelCatalogStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load_or_new(cache_path: impl AsRef<Path>) -> Self {
        let path = cache_path.as_ref().to_path_buf();
        let mut store = Self {
            cache_path: Some(path.clone()),
            local_machine_id: None,
            entries: BTreeMap::new(),
        };
        if let Ok(raw) = fs::read_to_string(&path)
            && let Ok(parsed) = serde_json::from_str::<PersistedCatalogFile>(&raw)
        {
            store.entries = parsed.entries;
        }
        store
    }

    pub fn set_local_machine_id(&mut self, machine_id: Option<String>) {
        self.local_machine_id = machine_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != "local");
    }

    pub fn local_machine_id(&self) -> Option<&str> {
        self.local_machine_id.as_deref()
    }

    pub fn is_remote_machine(&self, machine_id: Option<&str>) -> bool {
        self.normalize_machine_key(machine_id) != "local"
    }

    pub fn normalize_machine_key(&self, machine_id: Option<&str>) -> String {
        let trimmed = machine_id.map(str::trim).filter(|s| !s.is_empty());
        match trimmed {
            None | Some("local") => "local".to_string(),
            Some(mid) if self.local_machine_id.as_deref() == Some(mid) => "local".to_string(),
            Some(mid) => mid.to_string(),
        }
    }

    pub fn get(&self, machine_id: Option<&str>, profile_id: &str) -> Option<&ProfileCatalogEntry> {
        let mkey = self.normalize_machine_key(machine_id);
        self.entries.get(&mkey)?.get(profile_id)
    }

    pub fn profiles_for_machine(&self, machine_id: Option<&str>) -> Vec<ProfileCatalogEntry> {
        let mkey = self.normalize_machine_key(machine_id);
        self.entries
            .get(&mkey)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn pick_ready_profile(&self, machine_id: Option<&str>) -> Option<String> {
        let mkey = self.normalize_machine_key(machine_id);
        let map = self.entries.get(&mkey)?;
        map.values()
            .find(|p| p.available && p.auth_status.as_deref() == Some("ready"))
            .or_else(|| map.values().find(|p| p.is_usable()))
            .or_else(|| map.values().find(|p| p.available))
            .map(|p| p.profile_id.clone())
    }

    /// 吸收 `agent.profile_list` 响应，保留已通过会话事件学习到的 `available_efforts`。
    pub fn ingest_profile_list(&mut self, machine_id: Option<&str>, val: &Value) -> bool {
        let Some(items) = val.get("items").and_then(Value::as_array) else {
            return false;
        };
        let mkey = self.normalize_machine_key(machine_id);
        let machine_map = self.entries.entry(mkey).or_default();
        let now = now_unix_secs();
        let mut changed = false;

        for item in items {
            let Some(profile_id) = item
                .get("profile_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let display_name = item
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let available = item
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let auth_status = item
                .get("auth_status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let models: Vec<AgentModelOption> = item
                .get("available_models")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            let model_id = m
                                .get("model_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())?
                                .to_string();
                            let name = m
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&model_id)
                                .to_string();
                            let description = m
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            Some(AgentModelOption {
                                model_id,
                                name,
                                description,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            let entry = machine_map
                .entry(profile_id.to_string())
                .or_insert_with(|| ProfileCatalogEntry {
                    profile_id: profile_id.to_string(),
                    ..Default::default()
                });
            let prev = entry.clone();
            entry.display_name = display_name.or(entry.display_name.clone());
            entry.available = available;
            entry.auth_status = auth_status;
            if !models.is_empty() {
                entry.available_models = models;
            }
            if prev.display_name != entry.display_name
                || prev.available != entry.available
                || prev.auth_status != entry.auth_status
                || prev.available_models != entry.available_models
            {
                entry.updated_at = now;
                changed = true;
            }
        }

        if changed {
            self.save_to_disk();
        }
        changed
    }

    /// 从运行中会话事件学习 `(machine_id, profile_id)` 的模型列表。
    pub fn learn_session_models(
        &mut self,
        machine_id: Option<&str>,
        profile_id: &str,
        models: &[AgentModelOption],
    ) -> bool {
        if profile_id.trim().is_empty() || models.is_empty() {
            return false;
        }
        let mkey = self.normalize_machine_key(machine_id);
        let entry = self
            .entries
            .entry(mkey)
            .or_default()
            .entry(profile_id.to_string())
            .or_insert_with(|| ProfileCatalogEntry {
                profile_id: profile_id.to_string(),
                available: true,
                auth_status: Some("ready".to_string()),
                ..Default::default()
            });
        if entry.available_models == models {
            return false;
        }
        entry.available = true;
        entry.available_models = models.to_vec();
        entry.updated_at = now_unix_secs();
        self.save_to_disk();
        true
    }

    /// 从运行中会话事件学习 `(machine_id, profile_id)` 支持的 Effort 列表。
    pub fn learn_session_efforts(
        &mut self,
        machine_id: Option<&str>,
        profile_id: &str,
        efforts: &[AgentEffortOption],
    ) -> bool {
        if profile_id.trim().is_empty() || efforts.is_empty() {
            return false;
        }
        let mkey = self.normalize_machine_key(machine_id);
        let entry = self
            .entries
            .entry(mkey)
            .or_default()
            .entry(profile_id.to_string())
            .or_insert_with(|| ProfileCatalogEntry {
                profile_id: profile_id.to_string(),
                available: true,
                auth_status: Some("ready".to_string()),
                ..Default::default()
            });
        if entry.available_efforts == efforts {
            return false;
        }
        entry.available = true;
        entry.available_efforts = efforts.to_vec();
        entry.updated_at = now_unix_secs();
        self.save_to_disk();
        true
    }

    /// 供 `--mock` 离线开发模式注入多厂商命名风格（含 `YYYY-MM-DD` 与 `YYYYMMDD`）的模拟目录，
    /// 并返回对应的 `agent.profile_list` 形状 JSON。
    pub fn seed_mock_catalog(&mut self) -> Value {
        let now = now_unix_secs();
        let claude = ProfileCatalogEntry {
            profile_id: "claude-code-acp".to_string(),
            display_name: Some("Claude Code".to_string()),
            available: true,
            auth_status: Some("ready".to_string()),
            available_models: vec![
                AgentModelOption {
                    model_id: "claude-sonnet-4-6".to_string(),
                    name: "Claude Sonnet 4.6".to_string(),
                    description: Some("For complex work and everyday tasks".to_string()),
                },
                AgentModelOption {
                    model_id: "claude-opus-4-6".to_string(),
                    name: "Claude Opus 4.6".to_string(),
                    description: Some("Deep reasoning and architectural work".to_string()),
                },
                AgentModelOption {
                    model_id: "claude-haiku-4-5".to_string(),
                    name: "Claude Haiku 4.5".to_string(),
                    description: Some("Most efficient for simpler tasks".to_string()),
                },
                AgentModelOption {
                    model_id: "claude-3-5-sonnet-20241022".to_string(),
                    name: "Claude 3.5 Sonnet (20241022)".to_string(),
                    description: Some("Legacy dated snapshot".to_string()),
                },
            ],
            available_efforts: vec![
                AgentEffortOption {
                    value: "low".to_string(),
                    name: "Low".to_string(),
                    description: Some("Fastest responses with minimal thinking".to_string()),
                },
                AgentEffortOption {
                    value: "medium".to_string(),
                    name: "Medium".to_string(),
                    description: Some("Balanced depth and latency".to_string()),
                },
                AgentEffortOption {
                    value: "high".to_string(),
                    name: "High".to_string(),
                    description: Some("Thorough multi-step reasoning".to_string()),
                },
                AgentEffortOption {
                    value: "max".to_string(),
                    name: "Max".to_string(),
                    description: Some("Maximum reasoning budget".to_string()),
                },
            ],
            updated_at: now,
        };
        let codex = ProfileCatalogEntry {
            profile_id: "codex-acp".to_string(),
            display_name: Some("Codex".to_string()),
            available: true,
            auth_status: Some("ready".to_string()),
            available_models: vec![
                AgentModelOption {
                    model_id: "gpt-5.3-codex".to_string(),
                    name: "GPT-5.3 Codex".to_string(),
                    description: Some("High-throughput coding & refactoring".to_string()),
                },
                AgentModelOption {
                    model_id: "gpt-5-mini".to_string(),
                    name: "GPT-5 Mini".to_string(),
                    description: Some("Fast lightweight edits & queries".to_string()),
                },
                AgentModelOption {
                    model_id: "gpt-4.1-2025-04-14".to_string(),
                    name: "GPT-4.1 (2025-04-14)".to_string(),
                    description: Some("Dated snapshot model".to_string()),
                },
            ],
            available_efforts: vec![
                AgentEffortOption {
                    value: "low".to_string(),
                    name: "Low".to_string(),
                    description: None,
                },
                AgentEffortOption {
                    value: "medium".to_string(),
                    name: "Medium".to_string(),
                    description: None,
                },
                AgentEffortOption {
                    value: "high".to_string(),
                    name: "High".to_string(),
                    description: None,
                },
            ],
            updated_at: now,
        };
        let gemini = ProfileCatalogEntry {
            profile_id: "gemini".to_string(),
            display_name: Some("Gemini CLI".to_string()),
            available: true,
            auth_status: Some("ready".to_string()),
            available_models: vec![
                AgentModelOption {
                    model_id: "gemini-2.5-pro".to_string(),
                    name: "Gemini 2.5 Pro".to_string(),
                    description: Some("Reasoning & multimodal design".to_string()),
                },
                AgentModelOption {
                    model_id: "gemini-2.5-flash".to_string(),
                    name: "Gemini 2.5 Flash".to_string(),
                    description: Some("Low-latency fast tasks".to_string()),
                },
            ],
            available_efforts: vec![
                AgentEffortOption {
                    value: "low".to_string(),
                    name: "Low".to_string(),
                    description: None,
                },
                AgentEffortOption {
                    value: "medium".to_string(),
                    name: "Medium".to_string(),
                    description: None,
                },
                AgentEffortOption {
                    value: "high".to_string(),
                    name: "High".to_string(),
                    description: None,
                },
            ],
            updated_at: now,
        };

        let items = vec![claude.clone(), codex.clone(), gemini.clone()];
        let map = self.entries.entry("local".to_string()).or_default();
        for p in &items {
            map.insert(p.profile_id.clone(), p.clone());
        }
        // `agent.profile_list` 在线协议使用 snake_case（`profile_id` / `available_models`）
        let wire_items: Vec<Value> = items
            .iter()
            .map(|p| {
                json!({
                    "profile_id": p.profile_id,
                    "display_name": p.display_name,
                    "available": p.available,
                    "auth_status": p.auth_status,
                    "available_models": p.available_models,
                })
            })
            .collect();
        json!({ "items": wire_items })
    }

    fn save_to_disk(&self) {
        let Some(ref path) = self.cache_path else {
            return;
        };
        let persisted = PersistedCatalogFile {
            entries: self.entries.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&persisted)
            && let Err(err) = write_atomic(path, &bytes)
        {
            log::warn!(
                "[model-families] 持久化目录缓存失败 {}: {err}",
                path.display()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 精确 + 正则匹配、双日期格式 latest 版本排序与安全 Effort 裁剪
// ---------------------------------------------------------------------------

/// 判断规则字符串是否为 `/pattern/` 或 `/pattern/i` 正则语法。
pub fn parse_regex_literal(raw: &str) -> Option<(&str, bool)> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix('/')?;
    if let Some(body) = rest.strip_suffix("/i")
        && !body.is_empty()
    {
        return Some((body, true));
    }
    if let Some(body) = rest.strip_suffix('/')
        && !body.is_empty()
    {
        return Some((body, false));
    }
    None
}

pub fn is_regex_pattern(raw: &str) -> bool {
    parse_regex_literal(raw).is_some()
}

#[derive(Default)]
struct RegexCache {
    compiled: HashMap<(String, bool), Result<Regex, String>>,
}

impl RegexCache {
    fn get_or_compile(&mut self, pattern: &str, case_insensitive: bool) -> Result<&Regex, String> {
        let key = (pattern.to_string(), case_insensitive);
        if !self.compiled.contains_key(&key) {
            let built = RegexBuilder::new(pattern)
                .case_insensitive(case_insensitive)
                .size_limit(64 * 1024)
                .dfa_size_limit(64 * 1024)
                .build()
                .map_err(|e| e.to_string());
            self.compiled.insert(key.clone(), built);
        }
        match self.compiled.get(&key).unwrap() {
            Ok(re) => Ok(re),
            Err(err) => Err(err.clone()),
        }
    }
}

/// 从模型 ID 中剥离 `YYYY-MM-DD` 与 6–8 位紧凑日期（`YYYYMMDD` / `YYYYMM`），
/// 分别提取主/次版本号元组与日期元组，用于 `select: "latest"` 确定性降序比较。
pub fn extract_version_and_date(model_id: &str) -> (Vec<u64>, Vec<u64>) {
    let mut dates: Vec<u64> = Vec::new();
    let mut cleaned = model_id.to_ascii_lowercase();

    // 1) 剥离连字符日期 YYYY-MM-DD（如 gpt-4.1-2025-04-14）
    let mut i = 0;
    let bytes = cleaned.as_bytes().to_vec();
    let mut stripped = String::with_capacity(cleaned.len());
    while i < bytes.len() {
        if i + 10 <= bytes.len()
            && bytes[i..i + 4].iter().all(u8::is_ascii_digit)
            && bytes[i + 4] == b'-'
            && bytes[i + 5..i + 7].iter().all(u8::is_ascii_digit)
            && bytes[i + 7] == b'-'
            && bytes[i + 8..i + 10].iter().all(u8::is_ascii_digit)
        {
            let y: u64 = std::str::from_utf8(&bytes[i..i + 4])
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            let m: u64 = std::str::from_utf8(&bytes[i + 5..i + 7])
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            let d: u64 = std::str::from_utf8(&bytes[i + 8..i + 10])
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            if (2020..=2099).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
                dates.push(y * 10000 + m * 100 + d);
                stripped.push(' ');
                i += 10;
                continue;
            }
        }
        stripped.push(bytes[i] as char);
        i += 1;
    }
    cleaned = stripped;

    // 2) 扫描数字段：6–8 位形如 20241022 / 202605 归入日期，其余短数字归入版本元组
    let mut versions: Vec<u64> = Vec::new();
    let mut cur = String::new();
    let flush = |buf: &mut String, versions: &mut Vec<u64>, dates: &mut Vec<u64>| {
        if buf.is_empty() {
            return;
        }
        let s = std::mem::take(buf);
        if (s.len() == 8 || s.len() == 6)
            && let Ok(val) = s.parse::<u64>()
        {
            let year = if s.len() == 8 {
                val / 10000
            } else {
                val / 100
            };
            let month = if s.len() == 8 {
                (val / 100) % 100
            } else {
                val % 100
            };
            if (2020..=2099).contains(&year) && (1..=12).contains(&month) {
                dates.push(if s.len() == 6 { val * 100 } else { val });
                return;
            }
        }
        if let Ok(num) = s.parse::<u64>() {
            versions.push(num);
        }
    };

    for ch in cleaned.chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else {
            flush(&mut cur, &mut versions, &mut dates);
        }
    }
    flush(&mut cur, &mut versions, &mut dates);
    (versions, dates)
}

fn select_best_match<'a>(
    matches: &[(usize, &'a AgentModelOption)],
    strategy: ModelSelectStrategy,
) -> Option<&'a AgentModelOption> {
    if matches.is_empty() {
        return None;
    }
    match strategy {
        ModelSelectStrategy::First => Some(matches[0].1),
        ModelSelectStrategy::Latest => {
            let mut best_idx = 0usize;
            let mut best_key = {
                let (v, d) = extract_version_and_date(&matches[0].1.model_id);
                (v, d, std::cmp::Reverse(matches[0].0))
            };
            for (idx, (orig_idx, opt)) in matches.iter().enumerate().skip(1) {
                let (v, d) = extract_version_and_date(&opt.model_id);
                let key = (v, d, std::cmp::Reverse(*orig_idx));
                if key > best_key {
                    best_key = key;
                    best_idx = idx;
                }
            }
            Some(matches[best_idx].1)
        }
    }
}

fn match_rule_against_models<'a>(
    rule: &str,
    models: &'a [AgentModelOption],
    strategy: ModelSelectStrategy,
    cache: &mut RegexCache,
) -> Result<Option<&'a AgentModelOption>, String> {
    let trimmed = rule.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if let Some((body, ci)) = parse_regex_literal(trimmed) {
        let re = cache.get_or_compile(body, ci)?;
        let by_id: Vec<(usize, &AgentModelOption)> = models
            .iter()
            .enumerate()
            .filter(|(_, opt)| re.is_match(&opt.model_id))
            .collect();
        if !by_id.is_empty() {
            return Ok(select_best_match(&by_id, strategy));
        }
        let by_name: Vec<(usize, &AgentModelOption)> = models
            .iter()
            .enumerate()
            .filter(|(_, opt)| re.is_match(&opt.name))
            .collect();
        return Ok(select_best_match(&by_name, strategy));
    }

    // 精确匹配（忽略大小写）
    Ok(models
        .iter()
        .find(|opt| opt.model_id.eq_ignore_ascii_case(trimmed)))
}

fn effort_rank(raw: &str) -> Option<i32> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "minimal" => Some(0),
        "low" => Some(1),
        "medium" | "med" | "normal" | "balanced" => Some(2),
        "high" => Some(3),
        "max" | "xhigh" | "ultra" | "highest" => Some(4),
        _ => None,
    }
}

/// 安全裁剪 `effort`：
/// - `available` 非空时按精确匹配或最近等级降级；
/// - `available` 为空（尚未探测过该 profile）时原样透传，避免首次会话误丢 `effort`。
pub fn clamp_effort(desired: Option<&str>, available: &[AgentEffortOption]) -> Option<String> {
    let raw = desired.map(str::trim).filter(|s| !s.is_empty())?;
    if available.is_empty() {
        return Some(raw.to_string());
    }
    if let Some(exact) = available
        .iter()
        .find(|opt| opt.value.eq_ignore_ascii_case(raw) || opt.name.eq_ignore_ascii_case(raw))
    {
        return Some(exact.value.clone());
    }
    let target_rank = effort_rank(raw)?;
    let mut best: Option<(&AgentEffortOption, i32, i32)> = None;
    for opt in available {
        let Some(r) = effort_rank(&opt.value).or_else(|| effort_rank(&opt.name)) else {
            continue;
        };
        let dist = (r - target_rank).abs();
        let prefer_lower = if r <= target_rank { 0 } else { 1 };
        match best {
            None => best = Some((opt, dist, prefer_lower)),
            Some((_, best_dist, best_dir))
                if (dist, prefer_lower) < (best_dist, best_dir) =>
            {
                best = Some((opt, dist, prefer_lower));
            }
            _ => {}
        }
    }
    best.map(|(opt, _, _)| opt.value.clone())
}

// ---------------------------------------------------------------------------
// 本地项目根与 Worktree 归并（纯文件读取，不 spawn git 子进程）
// ---------------------------------------------------------------------------

/// 规范化本地工作区路径，并将 git worktree 归并至主仓根目录。
pub fn normalize_project_root(path: &Path) -> PathBuf {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut cur = canonical.as_path();
    loop {
        let dot_git = cur.join(".git");
        if let Ok(meta) = fs::symlink_metadata(&dot_git) {
            if meta.is_dir() {
                return cur.to_path_buf();
            }
            if meta.is_file()
                && let Ok(content) = fs::read_to_string(&dot_git)
                && let Some(raw_gitdir) = content
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("gitdir:"))
                    .map(str::trim)
            {
                let gitdir_path = {
                    let p = PathBuf::from(raw_gitdir);
                    if p.is_absolute() { p } else { cur.join(p) }
                };
                let gitdir_canon = gitdir_path
                    .canonicalize()
                    .unwrap_or_else(|_| gitdir_path.clone());
                // 优先读 commondir
                let common_file = gitdir_canon.join("commondir");
                if let Ok(common_raw) = fs::read_to_string(&common_file) {
                    let rel = common_raw.trim();
                    if !rel.is_empty() {
                        let common_dir = gitdir_canon.join(rel);
                        let common_canon = common_dir
                            .canonicalize()
                            .unwrap_or_else(|_| common_dir.clone());
                        if common_canon.file_name().and_then(|s| s.to_str()) == Some(".git")
                            && let Some(main_root) = common_canon.parent()
                        {
                            return main_root.to_path_buf();
                        }
                    }
                }
                // 回退：`<main>/.git/worktrees/<name>`
                if let Some(worktrees_dir) = gitdir_canon.parent()
                    && worktrees_dir.file_name().and_then(|s| s.to_str()) == Some("worktrees")
                    && let Some(dot_git_dir) = worktrees_dir.parent()
                    && dot_git_dir.file_name().and_then(|s| s.to_str()) == Some(".git")
                    && let Some(main_root) = dot_git_dir.parent()
                {
                    return main_root.to_path_buf();
                }
                return cur.to_path_buf();
            }
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    canonical
}

// ---------------------------------------------------------------------------
// 四层配置存储与热重载（ModelFamilyStore）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectOverridesSection {
    #[serde(default)]
    model_families: BTreeMap<String, ModelFamilyPatch>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsModelFamiliesFile {
    #[serde(default)]
    model_families: BTreeMap<String, ModelFamilyPatch>,
    /// 顶层便捷配置：为 `@ewe` 指定默认 Agent 后端 profile（等价于 `modelFamilies.ewe.profile`）。
    /// 当同层已显式声明 `modelFamilies.ewe.profile` 时，以 `modelFamilies.ewe.profile` 为准。
    #[serde(
        default,
        alias = "default_ewe_profile",
        alias = "defaultEweProfile",
        alias = "ewe_profile",
        alias = "eweProfile"
    )]
    default_ewe_profile: Option<String>,
    #[serde(default)]
    projects: BTreeMap<String, ProjectOverridesSection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    mtime_nanos: u128,
    len: u64,
}

fn read_file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(FileStamp {
        mtime_nanos,
        len: meta.len(),
    })
}

fn parse_settings_families_file(path: &Path) -> SettingsModelFamiliesFile {
    let Ok(raw) = fs::read_to_string(path) else {
        return SettingsModelFamiliesFile::default();
    };
    match serde_json::from_str::<SettingsModelFamiliesFile>(&raw) {
        Ok(mut parsed) => {
            if let Some(prof) = parsed
                .default_ewe_profile
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            {
                let entry = parsed.model_families.entry("ewe".to_string()).or_default();
                if entry.profile.is_none() {
                    entry.profile = Some(Value::String(prof));
                }
            }
            parsed
        }
        Err(err) => {
            log::warn!(
                "[model-families] 解析 {} 失败，已忽略本层配置: {err}",
                path.display()
            );
            SettingsModelFamiliesFile::default()
        }
    }
}

#[derive(Debug, Clone)]
struct CachedWorkspaceLayer {
    stamp: Option<FileStamp>,
    patches: BTreeMap<String, ModelFamilyPatch>,
}

pub struct ModelFamilyStore {
    /// 可写的用户级配置文件路径（普通模式为 `config_dir/settings.json`，`--dev-defaults` 为 `state_dir/dev-settings.json`）
    user_settings_path: PathBuf,
    /// `--dev-defaults` 下的只读仓库基底（`defaults/settings.json`），普通模式下为 `None`
    base_readonly_settings_path: Option<PathBuf>,
    settings_lock: SettingsFileLock,
    dev_defaults: bool,
    base_stamp: Option<FileStamp>,
    base_doc: SettingsModelFamiliesFile,
    user_stamp: Option<FileStamp>,
    user_doc: SettingsModelFamiliesFile,
    workspace_cache: HashMap<PathBuf, CachedWorkspaceLayer>,
    regex_cache: RegexCache,
}

impl ModelFamilyStore {
    pub fn new(
        user_settings_path: PathBuf,
        base_readonly_settings_path: Option<PathBuf>,
        settings_lock: SettingsFileLock,
        dev_defaults: bool,
    ) -> Self {
        let mut store = Self {
            user_settings_path,
            base_readonly_settings_path,
            settings_lock,
            dev_defaults,
            base_stamp: None,
            base_doc: SettingsModelFamiliesFile::default(),
            user_stamp: None,
            user_doc: SettingsModelFamiliesFile::default(),
            workspace_cache: HashMap::new(),
            regex_cache: RegexCache::default(),
        };
        store.reload_if_changed();
        store
    }

    pub fn user_settings_path(&self) -> &Path {
        &self.user_settings_path
    }

    pub fn is_dev_defaults(&self) -> bool {
        self.dev_defaults
    }

    /// 检查用户级（及 dev 只读基底）文件 `(mtime, len)` 是否有变，有变则重载并返回 `true`。
    pub fn reload_if_changed(&mut self) -> bool {
        let mut changed = false;
        if let Some(ref base_path) = self.base_readonly_settings_path {
            let stamp = read_file_stamp(base_path);
            if stamp != self.base_stamp {
                self.base_doc = parse_settings_families_file(base_path);
                self.base_stamp = stamp;
                changed = true;
            }
        }
        let stamp = read_file_stamp(&self.user_settings_path);
        if stamp != self.user_stamp {
            self.user_doc = parse_settings_families_file(&self.user_settings_path);
            self.user_stamp = stamp;
            changed = true;
        }
        changed
    }

    /// 强制重新加载用户配置并清空工作区缓存（供 watcher / 信任变更调用）。
    pub fn force_reload(&mut self) {
        self.base_stamp = None;
        self.user_stamp = None;
        self.workspace_cache.clear();
        self.reload_if_changed();
    }

    fn load_workspace_layer(
        &mut self,
        project_root: &Path,
        trust: Option<&ProjectTrustStore>,
    ) -> BTreeMap<String, ModelFamilyPatch> {
        let normalized = normalize_project_root(project_root);
        // 信任校验：`--dev-defaults` 对当前仓库默认信任；其余必须经 `ProjectTrustStore` 实时摘要通过
        let allowed = if self.dev_defaults {
            true
        } else if let Some(trust_store) = trust {
            match ProjectTrustStore::scan_workspace(&normalized) {
                Ok(scan) => {
                    scan.settings_file.is_some()
                        && (trust_store.is_trusted(&scan, "settings")
                            || trust_store.is_trusted(&scan, "bots"))
                }
                Err(_) => false,
            }
        } else {
            false
        };
        if !allowed {
            return BTreeMap::new();
        }

        let ws_path = normalized.join(".agents/settings.json");
        let stamp = read_file_stamp(&ws_path);
        if let Some(cached) = self.workspace_cache.get(&normalized)
            && cached.stamp == stamp
        {
            return cached.patches.clone();
        }
        let patches = if stamp.is_some() {
            parse_settings_families_file(&ws_path).model_families
        } else {
            BTreeMap::new()
        };
        self.workspace_cache.insert(
            normalized,
            CachedWorkspaceLayer {
                stamp,
                patches: patches.clone(),
            },
        );
        patches
    }

    /// 四层字段级合并，返回 `family_id -> (effective_spec, highest_source_layer)`。
    pub fn merged_families(
        &mut self,
        project_root: Option<&Path>,
        project_key: Option<&str>,
        is_remote: bool,
        trust: Option<&ProjectTrustStore>,
    ) -> BTreeMap<String, (ModelFamilySpec, FamilyLayerSource)> {
        self.reload_if_changed();

        // Layer 1: Builtin
        let mut out: BTreeMap<String, (ModelFamilySpec, FamilyLayerSource)> =
            builtin_model_families()
                .into_iter()
                .map(|(k, v)| (k, (v, FamilyLayerSource::Builtin)))
                .collect();

        // Layer 2a (dev-defaults 只读基底) + Layer 2b (User)
        for (id, patch) in self.base_doc.model_families.clone() {
            apply_layer_patch(&mut out, &id, &patch, FamilyLayerSource::User);
        }
        for (id, patch) in self.user_doc.model_families.clone() {
            apply_layer_patch(&mut out, &id, &patch, FamilyLayerSource::User);
        }

        // Layer 3: Workspace (.agents/settings.json，仅本地受信任工作区)
        let normalized_root = if !is_remote {
            project_root.map(normalize_project_root)
        } else {
            None
        };
        if let Some(ref root) = normalized_root {
            let ws_patches = self.load_workspace_layer(root, trust);
            for (id, patch) in ws_patches {
                apply_layer_patch(&mut out, &id, &patch, FamilyLayerSource::Workspace);
            }
        }

        // Layer 4: Project Override (`projects[key].modelFamilies`)
        let effective_key = project_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                normalized_root
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            });
        if let Some(ref key) = effective_key {
            if let Some(sec) = self.base_doc.projects.get(key).cloned() {
                for (id, patch) in sec.model_families {
                    apply_layer_patch(&mut out, &id, &patch, FamilyLayerSource::Project);
                }
            }
            if let Some(sec) = self.user_doc.projects.get(key).cloned() {
                for (id, patch) in sec.model_families {
                    apply_layer_patch(&mut out, &id, &patch, FamilyLayerSource::Project);
                }
            }
        }

        // 保护 `default` 永远不可隐藏
        if let Some((spec, _)) = out.get_mut("default") {
            spec.hidden = false;
        }
        out
    }

    /// 计算 `Builtin + User + Workspace` 基准层（不含第 4 层 Project Override），供差异保存比对。
    fn merged_base_without_project_override(
        &mut self,
        project_root: Option<&Path>,
        is_remote: bool,
        trust: Option<&ProjectTrustStore>,
    ) -> BTreeMap<String, ModelFamilySpec> {
        self.reload_if_changed();
        let mut out: BTreeMap<String, (ModelFamilySpec, FamilyLayerSource)> =
            builtin_model_families()
                .into_iter()
                .map(|(k, v)| (k, (v, FamilyLayerSource::Builtin)))
                .collect();
        for (id, patch) in self.base_doc.model_families.clone() {
            apply_layer_patch(&mut out, &id, &patch, FamilyLayerSource::User);
        }
        for (id, patch) in self.user_doc.model_families.clone() {
            apply_layer_patch(&mut out, &id, &patch, FamilyLayerSource::User);
        }
        if !is_remote
            && let Some(root) = project_root.map(normalize_project_root)
        {
            let ws_patches = self.load_workspace_layer(&root, trust);
            for (id, patch) in ws_patches {
                apply_layer_patch(&mut out, &id, &patch, FamilyLayerSource::Workspace);
            }
        }
        out.into_iter().map(|(k, (v, _))| (k, v)).collect()
    }

    /// 解析单个家族在给定 `(machine_id, current_profile_id)` 下的真实路由目标。
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_family_target(
        &mut self,
        family_id: &str,
        machine_id: Option<&str>,
        current_profile_id: Option<&str>,
        effort_override: Option<&str>,
        project_root: Option<&Path>,
        project_key: Option<&str>,
        is_remote: bool,
        trust: Option<&ProjectTrustStore>,
        catalog: &ModelCatalogStore,
    ) -> ResolvedModelProvenance {
        let merged = self.merged_families(project_root, project_key, is_remote, trust);
        self.resolve_from_merged(
            family_id,
            machine_id,
            current_profile_id,
            effort_override,
            &merged,
            catalog,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_from_merged(
        &mut self,
        family_id: &str,
        machine_id: Option<&str>,
        current_profile_id: Option<&str>,
        effort_override: Option<&str>,
        merged: &BTreeMap<String, (ModelFamilySpec, FamilyLayerSource)>,
        catalog: &ModelCatalogStore,
        is_default_fallback: bool,
    ) -> ResolvedModelProvenance {
        let requested_id = family_id.trim().to_ascii_lowercase();
        let Some((spec, _)) = merged.get(&requested_id) else {
            if !is_default_fallback && requested_id != "default" {
                let mut res = self.resolve_from_merged(
                    "default",
                    machine_id,
                    current_profile_id,
                    effort_override,
                    merged,
                    catalog,
                    true,
                );
                res.fell_back = true;
                return res;
            }
            return ResolvedModelProvenance {
                family_id: Some("default".to_string()),
                profile_id: current_profile_id
                    .map(str::to_string)
                    .or_else(|| catalog.pick_ready_profile(machine_id)),
                resolved_model_id: None,
                resolved_model_name: None,
                resolved_effort: effort_override.map(str::to_string),
                matched_rule: None,
                fell_back: is_default_fallback,
                available: true,
                error: None,
            };
        };

        let strategy = spec.select.unwrap_or_default();
        let fallback_profile = current_profile_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| catalog.pick_ready_profile(machine_id));
        let primary_profile = spec.profile.clone().or_else(|| fallback_profile.clone());

        let mut first_regex_err: Option<String> = None;

        // 1) 主规则：`spec.model`
        if let Some(ref primary_rule) = spec.model {
            if let Some(res) = self.try_resolve_single_rule(
                &requested_id,
                primary_profile.as_deref(),
                primary_rule,
                effort_override.or(spec.effort.as_deref()),
                strategy,
                machine_id,
                catalog,
                is_default_fallback,
                &mut first_regex_err,
            ) {
                return res;
            }
        } else {
            // `spec.model == None`：显式交由目标 profile 的 harness 默认模型
            let entry = primary_profile
                .as_deref()
                .and_then(|pid| catalog.get(machine_id, pid));
            let profile_ok = match (spec.profile.as_deref(), entry) {
                (Some(_), Some(e)) => e.is_usable(),
                (Some(_), None) => catalog.profiles_for_machine(machine_id).is_empty(),
                (None, Some(e)) => e.is_usable(),
                (None, None) => true,
            };
            if profile_ok {
                let effs = entry
                    .map(|e| e.available_efforts.as_slice())
                    .unwrap_or(&[]);
                let clamped_effort = clamp_effort(effort_override.or(spec.effort.as_deref()), effs);
                return ResolvedModelProvenance {
                    family_id: Some(requested_id),
                    profile_id: primary_profile,
                    resolved_model_id: None,
                    resolved_model_name: None,
                    resolved_effort: clamped_effort,
                    matched_rule: Some("harness-default".to_string()),
                    fell_back: is_default_fallback,
                    available: true,
                    error: first_regex_err,
                };
            }
        }

        // 2) 回退链：`spec.fallbacks`（支持同 profile 与跨 profile）
        for fb in &spec.fallbacks {
            let fb_profile = fb
                .profile()
                .map(str::to_string)
                .or_else(|| primary_profile.clone());
            let fb_effort = effort_override
                .or(fb.effort())
                .or(spec.effort.as_deref());
            if let Some(mut res) = self.try_resolve_single_rule(
                &requested_id,
                fb_profile.as_deref(),
                fb.model(),
                fb_effort,
                strategy,
                machine_id,
                catalog,
                true,
                &mut first_regex_err,
            ) {
                res.fell_back = true;
                return res;
            }
        }

        // 3) 非 `default` 家族未命中 → 回退到 `default` 家族
        if !is_default_fallback && requested_id != "default" {
            let mut res = self.resolve_from_merged(
                "default",
                machine_id,
                current_profile_id,
                effort_override.or(spec.effort.as_deref()),
                merged,
                catalog,
                true,
            );
            res.fell_back = true;
            if res.error.is_none() {
                res.error = first_regex_err;
            }
            return res;
        }

        // 4) `default` 家族兜底：绝不传 `/regex/`，零命中仍回退至 harness 默认且保持 `available = true`
        let ready_profile = fallback_profile.or_else(|| catalog.pick_ready_profile(machine_id));
        let effs = ready_profile
            .as_deref()
            .and_then(|pid| catalog.get(machine_id, pid))
            .map(|e| e.available_efforts.as_slice())
            .unwrap_or(&[]);
        ResolvedModelProvenance {
            family_id: Some("default".to_string()),
            profile_id: ready_profile,
            resolved_model_id: None,
            resolved_model_name: None,
            resolved_effort: clamp_effort(effort_override.or(spec.effort.as_deref()), effs),
            matched_rule: Some("harness-default".to_string()),
            fell_back: is_default_fallback || spec.model.is_some(),
            available: true,
            error: first_regex_err,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_resolve_single_rule(
        &mut self,
        family_id: &str,
        target_profile: Option<&str>,
        rule: &str,
        desired_effort: Option<&str>,
        strategy: ModelSelectStrategy,
        machine_id: Option<&str>,
        catalog: &ModelCatalogStore,
        fell_back: bool,
        first_regex_err: &mut Option<String>,
    ) -> Option<ResolvedModelProvenance> {
        let entry = target_profile.and_then(|pid| catalog.get(machine_id, pid));

        // 若已知目录记录该 profile 不可用或未登录，直接跳过本规则走 fallback
        if let Some(e) = entry
            && !e.is_usable()
        {
            return None;
        }
        // 若已知该机器已有探测结果，但目标 profile 不存在，同样跳过本规则
        if target_profile.is_some()
            && entry.is_none()
            && !catalog.profiles_for_machine(machine_id).is_empty()
        {
            return None;
        }

        let models = entry.map(|e| e.available_models.as_slice()).unwrap_or(&[]);
        let efforts = entry
            .map(|e| e.available_efforts.as_slice())
            .unwrap_or(&[]);

        // 目录为空（探测 pending）：精确字符串可直接透传，正则项先校验语法但绝不透传原文
        if models.is_empty() {
            if let Some((body, ci)) = parse_regex_literal(rule) {
                if let Err(err) = self.regex_cache.get_or_compile(body, ci) {
                    log::warn!("[model-families] 非法正则 `{rule}`: {err}");
                    if first_regex_err.is_none() {
                        *first_regex_err = Some(format!("非法正则 `{rule}`: {err}"));
                    }
                }
                return None;
            }
            let exact = rule.trim();
            if exact.is_empty() {
                return None;
            }
            return Some(ResolvedModelProvenance {
                family_id: Some(family_id.to_string()),
                profile_id: target_profile.map(str::to_string),
                resolved_model_id: Some(exact.to_string()),
                resolved_model_name: Some(exact.to_string()),
                resolved_effort: clamp_effort(desired_effort, efforts),
                matched_rule: Some(exact.to_string()),
                fell_back,
                available: true,
                error: first_regex_err.clone(),
            });
        }

        match match_rule_against_models(rule, models, strategy, &mut self.regex_cache) {
            Ok(Some(matched)) => Some(ResolvedModelProvenance {
                family_id: Some(family_id.to_string()),
                profile_id: target_profile.map(str::to_string),
                resolved_model_id: Some(matched.model_id.clone()),
                resolved_model_name: Some(matched.name.clone()),
                resolved_effort: clamp_effort(desired_effort, efforts),
                matched_rule: Some(rule.trim().to_string()),
                fell_back,
                available: true,
                error: first_regex_err.clone(),
            }),
            Ok(None) => None,
            Err(err) => {
                log::warn!("[model-families] 非法正则 `{rule}`: {err}");
                if first_regex_err.is_none() {
                    *first_regex_err = Some(format!("非法正则 `{rule}`: {err}"));
                }
                None
            }
        }
    }

    /// 生成面向对话选择器与 Settings 面板的完整家族选项列表（按内置顺序 + 自定义字母序排列）。
    #[allow(clippy::too_many_arguments)]
    pub fn list_options(
        &mut self,
        machine_id: Option<&str>,
        current_profile_id: Option<&str>,
        project_root: Option<&Path>,
        project_key: Option<&str>,
        is_remote: bool,
        trust: Option<&ProjectTrustStore>,
        catalog: &ModelCatalogStore,
        bots: &BotStore,
    ) -> Vec<ConversationFamilyOption> {
        let merged = self.merged_families(project_root, project_key, is_remote, trust);

        // 反查引用每个家族的 Bots
        let mut used_map: HashMap<String, Vec<String>> = HashMap::new();
        for bot in bots.list() {
            if let Some(ref fam) = bot.model_family {
                used_map
                    .entry(fam.trim().to_ascii_lowercase())
                    .or_default()
                    .push(format!("@{}", bot.tag));
            }
        }
        for v in used_map.values_mut() {
            v.sort();
            v.dedup();
        }

        // 排序：内置 7 项按固定顺序，其余自定义家族按字母序
        let mut ordered_ids: Vec<String> = Vec::with_capacity(merged.len());
        for &builtin_id in BUILTIN_FAMILY_IDS {
            if merged.contains_key(builtin_id) {
                ordered_ids.push(builtin_id.to_string());
            }
        }
        for id in merged.keys() {
            if !is_builtin_family(id) {
                ordered_ids.push(id.clone());
            }
        }

        let mut out = Vec::with_capacity(ordered_ids.len());
        for family_id in ordered_ids {
            let (spec, source) = merged[&family_id].clone();
            // 预览该家族自身是否能直接命中（若只能降级到 default 则标注 fell_back 与 unavailable）
            let prov = self.resolve_direct_for_preview(
                &family_id,
                &spec,
                machine_id,
                current_profile_id,
                &merged,
                catalog,
            );
            out.push(ConversationFamilyOption {
                name: display_family_name(&family_id),
                description: spec.description.clone(),
                color: spec.color.clone(),
                profile: spec.profile.clone(),
                resolved_profile_id: prov.profile_id,
                resolved_model_id: prov.resolved_model_id,
                resolved_model_name: prov.resolved_model_name,
                effort: prov.resolved_effort,
                available: prov.available,
                fell_back: prov.fell_back,
                matched_by: prov.matched_rule,
                error: prov.error,
                hidden: spec.hidden,
                source,
                is_builtin: is_builtin_family(&family_id),
                used_by_bots: used_map.remove(&family_id).unwrap_or_default(),
                spec,
                family_id,
            });
        }
        out
    }

    /// 供 UI 预览的解析逻辑：
    /// - `default` 家族即使零命中仍为 `available = true`（回退 harness 默认）；
    /// - 其它家族若主规则与自身 `fallbacks` 均未命中（且并非空目录 pending 精确匹配），标为 `available = false` 并给出清晰原因，同时附带实际发送时的回退提示。
    fn resolve_direct_for_preview(
        &mut self,
        family_id: &str,
        spec: &ModelFamilySpec,
        machine_id: Option<&str>,
        current_profile_id: Option<&str>,
        merged: &BTreeMap<String, (ModelFamilySpec, FamilyLayerSource)>,
        catalog: &ModelCatalogStore,
    ) -> ResolvedModelProvenance {
        if family_id == "default" {
            return self.resolve_from_merged(
                "default",
                machine_id,
                current_profile_id,
                None,
                merged,
                catalog,
                false,
            );
        }

        let strategy = spec.select.unwrap_or_default();
        let fallback_profile = current_profile_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| catalog.pick_ready_profile(machine_id));
        let primary_profile = spec.profile.clone().or_else(|| fallback_profile.clone());
        let mut first_regex_err: Option<String> = None;

        if let Some(ref primary_rule) = spec.model {
            if let Some(res) = self.try_resolve_single_rule(
                family_id,
                primary_profile.as_deref(),
                primary_rule,
                spec.effort.as_deref(),
                strategy,
                machine_id,
                catalog,
                false,
                &mut first_regex_err,
            ) {
                return res;
            }
        } else {
            let entry = primary_profile
                .as_deref()
                .and_then(|pid| catalog.get(machine_id, pid));
            let ok = match (spec.profile.as_deref(), entry) {
                (Some(_), Some(e)) => e.is_usable(),
                (Some(_), None) => catalog.profiles_for_machine(machine_id).is_empty(),
                (None, Some(e)) => e.is_usable(),
                (None, None) => true,
            };
            if ok {
                let effs = entry
                    .map(|e| e.available_efforts.as_slice())
                    .unwrap_or(&[]);
                return ResolvedModelProvenance {
                    family_id: Some(family_id.to_string()),
                    profile_id: primary_profile,
                    resolved_model_id: None,
                    resolved_model_name: None,
                    resolved_effort: clamp_effort(spec.effort.as_deref(), effs),
                    matched_rule: Some("harness-default".to_string()),
                    fell_back: false,
                    available: true,
                    error: first_regex_err,
                };
            }
        }

        for fb in &spec.fallbacks {
            let fb_profile = fb
                .profile()
                .map(str::to_string)
                .or_else(|| primary_profile.clone());
            let fb_effort = fb.effort().or(spec.effort.as_deref());
            if let Some(mut res) = self.try_resolve_single_rule(
                family_id,
                fb_profile.as_deref(),
                fb.model(),
                fb_effort,
                strategy,
                machine_id,
                catalog,
                true,
                &mut first_regex_err,
            ) {
                res.fell_back = true;
                return res;
            }
        }

        // 自身规则及 fallbacks 均未命中：计算原因并返回 available = false
        let reason = if let Some(err) = first_regex_err {
            err
        } else if let Some(ref pid) = spec.profile {
            match catalog.get(machine_id, pid) {
                Some(e) if !e.available => format!("Profile `{pid}` 不可用"),
                Some(e) if e.auth_status.as_deref() == Some("missing_credentials") => {
                    format!("Profile `{pid}` 尚未登录")
                }
                None if !catalog.profiles_for_machine(machine_id).is_empty() => {
                    format!("当前机器未检测到 Profile `{pid}`")
                }
                _ => format!("Profile `{pid}` 无匹配模型"),
            }
        } else if catalog.profiles_for_machine(machine_id).is_empty() {
            "等待探测可用模型…".to_string()
        } else {
            "当前 profile 无匹配模型".to_string()
        };

        ResolvedModelProvenance {
            family_id: Some(family_id.to_string()),
            profile_id: primary_profile,
            resolved_model_id: None,
            resolved_model_name: None,
            resolved_effort: spec.effort.clone(),
            matched_rule: None,
            fell_back: true,
            available: false,
            error: Some(reason),
        }
    }

    /// 写入或更新家族配置（`scope`: `"user"` 或 `"project"`）。
    pub fn upsert_family(
        &mut self,
        scope: &str,
        project_root: Option<&Path>,
        project_key: Option<&str>,
        is_remote: bool,
        family_id: &str,
        mut spec: ModelFamilySpec,
        trust: Option<&ProjectTrustStore>,
    ) -> Result<()> {
        let id = validate_family_id(family_id)?;
        if id == "default" && spec.hidden {
            bail!("内置 `default` 家族不可隐藏");
        }
        // 清理空字符串字段
        spec.profile = spec
            .profile
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        spec.model = spec
            .model
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        spec.effort = spec
            .effort
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        spec.color = spec
            .color
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        spec.description = spec
            .description
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        match scope {
            "project" => {
                let effective_key = project_key
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        project_root.map(|p| {
                            if is_remote {
                                p.to_string_lossy().into_owned()
                            } else {
                                normalize_project_root(p).to_string_lossy().into_owned()
                            }
                        })
                    })
                    .context("项目级保存缺少 projectRoot 或 projectKey")?;
                let base_map =
                    self.merged_base_without_project_override(project_root, is_remote, trust);
                let base_spec = base_map.get(&id).cloned().unwrap_or_default();
                let diff = ModelFamilyPatch::diff(&base_spec, &spec);

                patch_settings_json_atomic(
                    &self.user_settings_path,
                    &self.settings_lock,
                    |root| {
                        let projects = root
                            .entry("projects".to_string())
                            .or_insert_with(|| Value::Object(Map::new()));
                        if !projects.is_object() {
                            *projects = Value::Object(Map::new());
                        }
                        let projects_map = projects.as_object_mut().unwrap();
                        if diff.is_empty() {
                            if let Some(proj_obj) = projects_map
                                .get_mut(&effective_key)
                                .and_then(Value::as_object_mut)
                                && let Some(mf_obj) = proj_obj
                                    .get_mut("modelFamilies")
                                    .and_then(Value::as_object_mut)
                            {
                                mf_obj.remove(&id);
                                if mf_obj.is_empty() {
                                    proj_obj.remove("modelFamilies");
                                }
                                if proj_obj.is_empty() {
                                    projects_map.remove(&effective_key);
                                }
                            }
                            if projects_map.is_empty() {
                                root.remove("projects");
                            }
                        } else {
                            let proj_entry = projects_map
                                .entry(effective_key.clone())
                                .or_insert_with(|| Value::Object(Map::new()));
                            if !proj_entry.is_object() {
                                *proj_entry = Value::Object(Map::new());
                            }
                            let proj_obj = proj_entry.as_object_mut().unwrap();
                            let mf_entry = proj_obj
                                .entry("modelFamilies".to_string())
                                .or_insert_with(|| Value::Object(Map::new()));
                            if !mf_entry.is_object() {
                                *mf_entry = Value::Object(Map::new());
                            }
                            let mf_obj = mf_entry.as_object_mut().unwrap();
                            if let Ok(val) = serde_json::to_value(&diff) {
                                mf_obj.insert(id.clone(), val);
                            }
                        }
                    },
                )?;
            }
            _ => {
                // User 层：相对 Builtin 计算差异（自定义家族写全量）
                let builtins = builtin_model_families();
                let patch = if let Some(builtin_spec) = builtins.get(&id) {
                    ModelFamilyPatch::diff(builtin_spec, &spec)
                } else {
                    ModelFamilyPatch::from_spec(&spec)
                };

                patch_settings_json_atomic(
                    &self.user_settings_path,
                    &self.settings_lock,
                    |root| {
                        let mf_entry = root
                            .entry("modelFamilies".to_string())
                            .or_insert_with(|| Value::Object(Map::new()));
                        if !mf_entry.is_object() {
                            *mf_entry = Value::Object(Map::new());
                        }
                        let mf_obj = mf_entry.as_object_mut().unwrap();
                        if patch.is_empty() && builtins.contains_key(&id) {
                            mf_obj.remove(&id);
                        } else if let Ok(val) = serde_json::to_value(&patch) {
                            mf_obj.insert(id.clone(), val);
                        }
                        if mf_obj.is_empty() {
                            root.remove("modelFamilies");
                        }
                        if id == "ewe" {
                            for alias in [
                                "default_ewe_profile",
                                "defaultEweProfile",
                                "ewe_profile",
                                "eweProfile",
                            ] {
                                root.remove(alias);
                            }
                        }
                    },
                )?;
            }
        }

        self.force_reload();
        Ok(())
    }

    /// 清除指定层级的单家族覆盖，回退至下层默认值。
    pub fn reset_family(
        &mut self,
        scope: &str,
        project_root: Option<&Path>,
        project_key: Option<&str>,
        is_remote: bool,
        family_id: &str,
    ) -> Result<()> {
        let id = validate_family_id(family_id)?;
        match scope {
            "project" => {
                let effective_key = project_key
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        project_root.map(|p| {
                            if is_remote {
                                p.to_string_lossy().into_owned()
                            } else {
                                normalize_project_root(p).to_string_lossy().into_owned()
                            }
                        })
                    })
                    .context("重置项目覆盖缺少 projectRoot 或 projectKey")?;
                patch_settings_json_atomic(
                    &self.user_settings_path,
                    &self.settings_lock,
                    |root| {
                        if let Some(projects_map) =
                            root.get_mut("projects").and_then(Value::as_object_mut)
                        {
                            if let Some(proj_obj) = projects_map
                                .get_mut(&effective_key)
                                .and_then(Value::as_object_mut)
                                && let Some(mf_obj) = proj_obj
                                    .get_mut("modelFamilies")
                                    .and_then(Value::as_object_mut)
                            {
                                mf_obj.remove(&id);
                                if mf_obj.is_empty() {
                                    proj_obj.remove("modelFamilies");
                                }
                                if proj_obj.is_empty() {
                                    projects_map.remove(&effective_key);
                                }
                            }
                            if projects_map.is_empty() {
                                root.remove("projects");
                            }
                        }
                    },
                )?;
            }
            _ => {
                patch_settings_json_atomic(
                    &self.user_settings_path,
                    &self.settings_lock,
                    |root| {
                        if let Some(mf_obj) = root
                            .get_mut("modelFamilies")
                            .and_then(Value::as_object_mut)
                        {
                            mf_obj.remove(&id);
                            if mf_obj.is_empty() {
                                root.remove("modelFamilies");
                            }
                        }
                        if id == "ewe" {
                            for alias in [
                                "default_ewe_profile",
                                "defaultEweProfile",
                                "ewe_profile",
                                "eweProfile",
                            ] {
                                root.remove(alias);
                            }
                        }
                    },
                )?;
            }
        }
        self.force_reload();
        Ok(())
    }

    /// 删除自定义家族（拒绝删除 `default` 与内置家族），返回仍引用该家族的 Bot 标签列表。
    pub fn delete_family(
        &mut self,
        scope: &str,
        project_root: Option<&Path>,
        project_key: Option<&str>,
        is_remote: bool,
        family_id: &str,
        bots: &BotStore,
    ) -> Result<Vec<String>> {
        let id = validate_family_id(family_id)?;
        if is_builtin_family(&id) {
            bail!("内置家族 `{id}` 不可删除，请改为设置 hidden=true 隐藏或执行 reset");
        }
        let affected_bots: Vec<String> = bots
            .list()
            .into_iter()
            .filter(|b| {
                b.model_family
                    .as_deref()
                    .is_some_and(|f| f.eq_ignore_ascii_case(&id))
            })
            .map(|b| format!("@{}", b.tag))
            .collect();
        self.reset_family(scope, project_root, project_key, is_remote, &id)?;
        Ok(affected_bots)
    }
}

fn apply_layer_patch(
    out: &mut BTreeMap<String, (ModelFamilySpec, FamilyLayerSource)>,
    raw_id: &str,
    patch: &ModelFamilyPatch,
    source: FamilyLayerSource,
) {
    let Ok(id) = validate_family_id(raw_id) else {
        log::warn!("[model-families] 跳过非法家族 ID `{raw_id}`");
        return;
    };
    let entry = out
        .entry(id)
        .or_insert_with(|| (ModelFamilySpec::default(), source));
    patch.apply_to(&mut entry.0);
    entry.1 = source;
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// HostModule：v1.model_families.{list,upsert,reset,delete}
// ---------------------------------------------------------------------------

pub struct ModelFamilyModule {
    store: Arc<Mutex<ModelFamilyStore>>,
    catalog: Arc<Mutex<ModelCatalogStore>>,
    bots: Arc<Mutex<BotStore>>,
    projects: Arc<Mutex<ProjectStore>>,
    trust: Arc<Mutex<ProjectTrustStore>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
}

impl ModelFamilyModule {
    pub fn new(
        store: Arc<Mutex<ModelFamilyStore>>,
        catalog: Arc<Mutex<ModelCatalogStore>>,
        bots: Arc<Mutex<BotStore>>,
        projects: Arc<Mutex<ProjectStore>>,
        trust: Arc<Mutex<ProjectTrustStore>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            store,
            catalog,
            bots,
            projects,
            trust,
            snapshots,
            on_changed,
        }
    }

    fn resolve_project_scope(
        payload: &Value,
        projects: &ProjectStore,
        catalog: &ModelCatalogStore,
    ) -> (Option<PathBuf>, Option<String>, bool) {
        let machine_id = payload
            .get("machineId")
            .or_else(|| payload.get("machine"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| catalog.is_remote_machine(Some(*s)));
        let is_remote = machine_id.is_some();

        let explicit_root = payload
            .get("projectRoot")
            .or_else(|| payload.get("cwd"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let explicit_key = payload
            .get("projectKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let project_id = payload
            .get("projectId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(root) = explicit_root {
            let key = explicit_key.or_else(|| {
                if is_remote {
                    Some(format!(
                        "{}:{}",
                        machine_id.unwrap_or("remote"),
                        root.to_string_lossy()
                    ))
                } else {
                    Some(normalize_project_root(&root).to_string_lossy().into_owned())
                }
            });
            return (Some(root), key, is_remote);
        }

        if let Some(pid) = project_id
            && let Some(proj) = projects.get(pid)
        {
            let proj_remote = is_remote || catalog.is_remote_machine(proj.machine_id.as_deref());
            let root = proj.workspace_path.as_ref().map(PathBuf::from);
            let key = explicit_key.or_else(|| {
                if proj_remote {
                    Some(proj.id.clone())
                } else {
                    root.as_ref()
                        .map(|p| normalize_project_root(p).to_string_lossy().into_owned())
                        .or_else(|| Some(proj.id.clone()))
                }
            });
            return (root, key, proj_remote);
        }

        (None, explicit_key, is_remote)
    }

    fn publish_default_snapshot(
        store: &Mutex<ModelFamilyStore>,
        catalog: &Mutex<ModelCatalogStore>,
        bots: &Mutex<BotStore>,
        trust: &Mutex<ProjectTrustStore>,
        snapshots: &Mutex<LiveSnapshotStore>,
    ) {
        let cat = catalog.lock().unwrap();
        let b = bots.lock().unwrap();
        let t = trust.lock().unwrap();
        let mut s = store.lock().unwrap();
        let items = s.list_options(None, None, None, None, false, Some(&t), &cat, &b);
        let dev_defaults = s.is_dev_defaults();
        let settings_path = s.user_settings_path().display().to_string();
        drop(s);
        drop(t);
        drop(b);
        drop(cat);
        snapshots.lock().unwrap().publish(
            topics::MODEL_FAMILIES,
            json!({
                "items": items,
                "devDefaults": dev_defaults,
                "settingsPath": settings_path,
            }),
        );
    }
}

impl HostModule for ModelFamilyModule {
    fn name(&self) -> &'static str {
        "model_families"
    }

    fn register(&self, reg: &mut HostRegistry) {
        // 1. v1.model_families.list
        {
            let store = Arc::clone(&self.store);
            let catalog = Arc::clone(&self.catalog);
            let bots = Arc::clone(&self.bots);
            let projects = Arc::clone(&self.projects);
            let trust = Arc::clone(&self.trust);
            reg.register_method(
                host_methods::MODEL_FAMILIES_LIST,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let catalog = Arc::clone(&catalog);
                    let bots = Arc::clone(&bots);
                    let projects = Arc::clone(&projects);
                    let trust = Arc::clone(&trust);
                    Box::pin(async move {
                        let machine_id = payload
                            .get("machineId")
                            .or_else(|| payload.get("machine"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let profile_id = payload
                            .get("profileId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let cat = catalog.lock().unwrap();
                        let (project_root, project_key, is_remote) =
                            Self::resolve_project_scope(&payload, &projects.lock().unwrap(), &cat);
                        let b = bots.lock().unwrap();
                        let t = trust.lock().unwrap();
                        let mut s = store.lock().unwrap();
                        let items = s.list_options(
                            machine_id,
                            profile_id,
                            project_root.as_deref(),
                            project_key.as_deref(),
                            is_remote,
                            Some(&t),
                            &cat,
                            &b,
                        );
                        let profiles = cat.profiles_for_machine(machine_id);
                        let dev_defaults = s.is_dev_defaults();
                        let settings_path = s.user_settings_path().display().to_string();
                        Ok(json!({
                            "items": items,
                            "profiles": profiles,
                            "projectKey": project_key,
                            "devDefaults": dev_defaults,
                            "settingsPath": settings_path,
                        }))
                    })
                }),
            );
        }

        // 2. v1.model_families.upsert
        {
            let store = Arc::clone(&self.store);
            let catalog = Arc::clone(&self.catalog);
            let bots = Arc::clone(&self.bots);
            let projects = Arc::clone(&self.projects);
            let trust = Arc::clone(&self.trust);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::MODEL_FAMILIES_UPSERT,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let catalog = Arc::clone(&catalog);
                    let bots = Arc::clone(&bots);
                    let projects = Arc::clone(&projects);
                    let trust = Arc::clone(&trust);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let scope = payload
                            .get("scope")
                            .and_then(Value::as_str)
                            .unwrap_or("user");
                        let family_id = payload
                            .get("familyId")
                            .or_else(|| payload.get("id"))
                            .and_then(Value::as_str)
                            .context("缺少 payload.familyId")?;
                        let spec_val = payload
                            .get("spec")
                            .cloned()
                            .context("缺少 payload.spec")?;
                        let spec: ModelFamilySpec =
                            serde_json::from_value(spec_val).context("解析 ModelFamilySpec 失败")?;
                        let (project_root, project_key, is_remote) = {
                            let cat = catalog.lock().unwrap();
                            Self::resolve_project_scope(&payload, &projects.lock().unwrap(), &cat)
                        };
                        {
                            let t = trust.lock().unwrap();
                            store.lock().unwrap().upsert_family(
                                scope,
                                project_root.as_deref(),
                                project_key.as_deref(),
                                is_remote,
                                family_id,
                                spec,
                                Some(&t),
                            )?;
                        }
                        Self::publish_default_snapshot(
                            &store, &catalog, &bots, &trust, &snapshots,
                        );
                        on_changed();
                        Ok(json!({ "ok": true, "familyId": family_id.trim() }))
                    })
                }),
            );
        }

        // 3. v1.model_families.reset
        {
            let store = Arc::clone(&self.store);
            let catalog = Arc::clone(&self.catalog);
            let bots = Arc::clone(&self.bots);
            let projects = Arc::clone(&self.projects);
            let trust = Arc::clone(&self.trust);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::MODEL_FAMILIES_RESET,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let catalog = Arc::clone(&catalog);
                    let bots = Arc::clone(&bots);
                    let projects = Arc::clone(&projects);
                    let trust = Arc::clone(&trust);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let scope = payload
                            .get("scope")
                            .and_then(Value::as_str)
                            .unwrap_or("user");
                        let family_id = payload
                            .get("familyId")
                            .or_else(|| payload.get("id"))
                            .and_then(Value::as_str)
                            .context("缺少 payload.familyId")?;
                        let (project_root, project_key, is_remote) = {
                            let cat = catalog.lock().unwrap();
                            Self::resolve_project_scope(&payload, &projects.lock().unwrap(), &cat)
                        };
                        store.lock().unwrap().reset_family(
                            scope,
                            project_root.as_deref(),
                            project_key.as_deref(),
                            is_remote,
                            family_id,
                        )?;
                        Self::publish_default_snapshot(
                            &store, &catalog, &bots, &trust, &snapshots,
                        );
                        on_changed();
                        Ok(json!({ "ok": true, "familyId": family_id.trim() }))
                    })
                }),
            );
        }

        // 4. v1.model_families.delete
        {
            let store = Arc::clone(&self.store);
            let catalog = Arc::clone(&self.catalog);
            let bots = Arc::clone(&self.bots);
            let projects = Arc::clone(&self.projects);
            let trust = Arc::clone(&self.trust);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::MODEL_FAMILIES_DELETE,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let catalog = Arc::clone(&catalog);
                    let bots = Arc::clone(&bots);
                    let projects = Arc::clone(&projects);
                    let trust = Arc::clone(&trust);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let scope = payload
                            .get("scope")
                            .and_then(Value::as_str)
                            .unwrap_or("user");
                        let family_id = payload
                            .get("familyId")
                            .or_else(|| payload.get("id"))
                            .and_then(Value::as_str)
                            .context("缺少 payload.familyId")?;
                        let (project_root, project_key, is_remote) = {
                            let cat = catalog.lock().unwrap();
                            Self::resolve_project_scope(&payload, &projects.lock().unwrap(), &cat)
                        };
                        let affected_bots = {
                            let b = bots.lock().unwrap();
                            store.lock().unwrap().delete_family(
                                scope,
                                project_root.as_deref(),
                                project_key.as_deref(),
                                is_remote,
                                family_id,
                                &b,
                            )?
                        };
                        Self::publish_default_snapshot(
                            &store, &catalog, &bots, &trust, &snapshots,
                        );
                        on_changed();
                        Ok(json!({
                            "deleted": true,
                            "familyId": family_id.trim(),
                            "affectedBots": affected_bots,
                        }))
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
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_family_id_rules() {
        assert_eq!(validate_family_id("fast").unwrap(), "fast");
        assert_eq!(validate_family_id("my_coding-2").unwrap(), "my_coding-2");
        assert!(validate_family_id("").is_err());
        assert!(validate_family_id("Fast").is_err());
        assert!(validate_family_id("-fast").is_err());
        assert!(validate_family_id("has space").is_err());
        assert!(validate_family_id(&"a".repeat(33)).is_err());
    }

    #[test]
    fn latest_strategy_separates_both_compact_and_hyphenated_dates() {
        let models = vec![
            AgentModelOption {
                model_id: "claude-3-5-sonnet-20241022".into(),
                name: "Claude 3.5 Sonnet".into(),
                description: None,
            },
            AgentModelOption {
                model_id: "claude-sonnet-4-6".into(),
                name: "Claude Sonnet 4.6".into(),
                description: None,
            },
            AgentModelOption {
                model_id: "gpt-4.1-2025-04-14".into(),
                name: "GPT 4.1".into(),
                description: None,
            },
            AgentModelOption {
                model_id: "gpt-5.3-codex".into(),
                name: "GPT 5.3 Codex".into(),
                description: None,
            },
        ];

        let mut cache = RegexCache::default();
        let claude = match_rule_against_models(
            "/sonnet/i",
            &models,
            ModelSelectStrategy::Latest,
            &mut cache,
        )
        .unwrap()
        .unwrap();
        assert_eq!(claude.model_id, "claude-sonnet-4-6");

        let gpt = match_rule_against_models(
            "/gpt/i",
            &models,
            ModelSelectStrategy::Latest,
            &mut cache,
        )
        .unwrap()
        .unwrap();
        assert_eq!(gpt.model_id, "gpt-5.3-codex");

        // 同主版本按日期降序
        let dated = vec![
            AgentModelOption {
                model_id: "gpt-4.1-2025-04-14".into(),
                name: "old".into(),
                description: None,
            },
            AgentModelOption {
                model_id: "gpt-4.1-2025-08-01".into(),
                name: "new".into(),
                description: None,
            },
        ];
        let picked = match_rule_against_models(
            "/gpt-4\\.1/i",
            &dated,
            ModelSelectStrategy::Latest,
            &mut cache,
        )
        .unwrap()
        .unwrap();
        assert_eq!(picked.model_id, "gpt-4.1-2025-08-01");
    }

    #[test]
    fn effort_clamp_passes_through_when_available_list_empty_and_clamps_when_known() {
        assert_eq!(clamp_effort(Some("high"), &[]), Some("high".to_string()));
        let opts = vec![
            AgentEffortOption {
                value: "low".into(),
                name: "Low".into(),
                description: None,
            },
            AgentEffortOption {
                value: "high".into(),
                name: "High".into(),
                description: None,
            },
        ];
        assert_eq!(clamp_effort(Some("max"), &opts), Some("high".to_string()));
        assert_eq!(clamp_effort(Some("medium"), &opts), Some("low".to_string()));
    }

    #[test]
    fn four_layer_merge_preserves_other_settings_and_respects_trust() {
        let dir = temp_dir("ewe-mf-merge");
        let user_settings = dir.join("settings.json");
        fs::write(
            &user_settings,
            r#"{
                "appearance": "dark",
                "font": "JetBrains Mono",
                "modelFamilies": {
                    "review": { "model": "/opus/i", "effort": "medium" }
                }
            }"#,
        )
        .unwrap();

        let repo = dir.join("repo");
        fs::create_dir_all(repo.join(".agents")).unwrap();
        fs::write(
            repo.join(".agents/settings.json"),
            r#"{"modelFamilies":{"review":{"effort":"high"}}}"#,
        )
        .unwrap();

        let trust_file = dir.join("trusted.json");
        let mut trust = ProjectTrustStore::load_or_new(&trust_file);
        let lock = new_settings_file_lock();
        let mut store = ModelFamilyStore::new(user_settings.clone(), None, lock, false);

        // 未信任项目：忽略 workspace 层的 effort=high
        let merged_untrusted = store.merged_families(Some(&repo), None, false, Some(&trust));
        assert_eq!(merged_untrusted["review"].0.effort.as_deref(), Some("medium"));
        assert_eq!(merged_untrusted["review"].0.model.as_deref(), Some("/opus/i"));

        // 批准信任后：字段级覆盖生效，保留 user 层的 model
        let scan = ProjectTrustStore::scan_workspace(&repo).unwrap();
        trust
            .approve(&scan.root, &scan.digest, vec!["settings".into()])
            .unwrap();
        let merged_trusted = store.merged_families(Some(&repo), None, false, Some(&trust));
        assert_eq!(merged_trusted["review"].0.effort.as_deref(), Some("high"));
        assert_eq!(merged_trusted["review"].0.model.as_deref(), Some("/opus/i"));
        assert_eq!(merged_trusted["review"].1, FamilyLayerSource::Workspace);

        // 写入项目级覆盖：只改 effort=max，确认不破坏 appearance / font
        let mut desired = merged_trusted["review"].0.clone();
        desired.effort = Some("max".to_string());
        store
            .upsert_family("project", Some(&repo), None, false, "review", desired, Some(&trust))
            .unwrap();

        let raw_after: Value =
            serde_json::from_str(&fs::read_to_string(&user_settings).unwrap()).unwrap();
        assert_eq!(raw_after["appearance"], "dark");
        assert_eq!(raw_after["font"], "JetBrains Mono");

        let merged_proj = store.merged_families(Some(&repo), None, false, Some(&trust));
        assert_eq!(merged_proj["review"].0.effort.as_deref(), Some("max"));
        assert_eq!(merged_proj["review"].1, FamilyLayerSource::Project);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_profile_fallback_and_default_always_available_and_never_emits_regex() {
        let dir = temp_dir("ewe-mf-resolve");
        let user_settings = dir.join("settings.json");
        fs::write(
            &user_settings,
            r#"{
                "modelFamilies": {
                    "coding": {
                        "profile": "codex-acp",
                        "model": "/[invalid-regex/",
                        "fallbacks": [
                            { "profile": "claude-code-acp", "model": "/sonnet/i", "effort": "high" }
                        ]
                    },
                    "default": {
                        "model": "/nonexistent-vendor/i"
                    }
                }
            }"#,
        )
        .unwrap();

        let mut catalog = ModelCatalogStore::new();
        catalog.ingest_profile_list(
            None,
            &json!({
                "items": [
                    {
                        "profile_id": "codex-acp",
                        "available": false,
                        "auth_status": "missing_credentials",
                        "available_models": []
                    },
                    {
                        "profile_id": "claude-code-acp",
                        "available": true,
                        "auth_status": "ready",
                        "available_models": [
                            { "model_id": "claude-sonnet-4-6", "name": "Claude Sonnet 4.6" }
                        ]
                    }
                ]
            }),
        );

        let mut store =
            ModelFamilyStore::new(user_settings, None, new_settings_file_lock(), false);

        // coding 命中跨 profile fallback -> claude-code-acp + claude-sonnet-4-6
        let coding = store.resolve_family_target(
            "coding",
            None,
            Some("claude-code-acp"),
            None,
            None,
            None,
            false,
            None,
            &catalog,
        );
        assert_eq!(coding.profile_id.as_deref(), Some("claude-code-acp"));
        assert_eq!(coding.resolved_model_id.as_deref(), Some("claude-sonnet-4-6"));
        assert!(coding.fell_back);
        assert!(coding.available);

        // default 零命中：不透传正则，回退 harness-default 且 available = true
        let def = store.resolve_family_target(
            "default",
            None,
            Some("claude-code-acp"),
            None,
            None,
            None,
            false,
            None,
            &catalog,
        );
        assert_eq!(def.resolved_model_id, None);
        assert!(def.available);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalizes_git_worktree_to_main_repo_root() {
        let dir = temp_dir("ewe-mf-wt");
        let main_repo = dir.join("main-repo");
        let wt_meta = main_repo.join(".git/worktrees/feat-x");
        fs::create_dir_all(&wt_meta).unwrap();
        fs::write(wt_meta.join("commondir"), "../..\n").unwrap();

        let wt_checkout = dir.join("wt-feat-x");
        fs::create_dir_all(wt_checkout.join("subdir")).unwrap();
        fs::write(
            wt_checkout.join(".git"),
            format!("gitdir: {}\n", wt_meta.display()),
        )
        .unwrap();

        let normalized = normalize_project_root(&wt_checkout.join("subdir"));
        assert_eq!(normalized, main_repo.canonicalize().unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_settings_json_atomic_refuses_corrupt_or_unreadable_settings_without_overwriting() {
        let dir = temp_dir("ewe-mf-patch");
        let lock = new_settings_file_lock();

        // 1. 不存在（NotFound）时可初始化新建
        let new_path = dir.join("new-settings.json");
        patch_settings_json_atomic(&new_path, &lock, |root| {
            root.insert("appearance".into(), json!("dark"));
        })
        .unwrap();
        let created: Value =
            serde_json::from_str(&fs::read_to_string(&new_path).unwrap()).unwrap();
        assert_eq!(created["appearance"], "dark");

        // 2. JSON 语法损坏（漏逗号）必须报错且原样保留原文件，不覆写为 {}
        let corrupt_path = dir.join("corrupt.json");
        let broken_raw = r#"{ "appearance": "dark" "theme": "night" }"#;
        fs::write(&corrupt_path, broken_raw).unwrap();
        let err = patch_settings_json_atomic(&corrupt_path, &lock, |root| {
            root.insert("appearance".into(), json!("light"));
        })
        .unwrap_err();
        assert!(err.to_string().contains("解析设置文件"), "err={err}");
        assert_eq!(fs::read_to_string(&corrupt_path).unwrap(), broken_raw);

        // 3. 根节点非对象必须报错且原样保留原文件
        let arr_path = dir.join("array.json");
        fs::write(&arr_path, "[1, 2, 3]").unwrap();
        assert!(
            patch_settings_json_atomic(&arr_path, &lock, |root| {
                root.insert("k".into(), json!("v"));
            })
            .is_err()
        );
        assert_eq!(fs::read_to_string(&arr_path).unwrap(), "[1, 2, 3]");

        // 4. 非 NotFound 读取失败（目录路径触发 IsADirectory）必须报错
        let dir_as_file = dir.join("dir-settings.json");
        fs::create_dir_all(&dir_as_file).unwrap();
        assert!(
            patch_settings_json_atomic(&dir_as_file, &lock, |root| {
                root.insert("k".into(), json!("v"));
            })
            .is_err()
        );
        assert!(dir_as_file.is_dir());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_ewe_family_supports_default_ewe_profile_shorthand_and_precedence() {
        let dir = temp_dir("ewe-mf-ewe-backend");
        let user_settings = dir.join("settings.json");

        // 1. 顶层 default_ewe_profile 映射到内置 ewe 家族，不影响 default 家族
        fs::write(
            &user_settings,
            r#"{ "default_ewe_profile": "codex-acp" }"#,
        )
        .unwrap();
        let mut store = ModelFamilyStore::new(
            user_settings.clone(),
            None,
            new_settings_file_lock(),
            false,
        );
        let merged = store.merged_families(None, None, false, None);
        assert_eq!(merged["ewe"].0.profile.as_deref(), Some("codex-acp"));
        assert_eq!(merged["default"].0.profile, None);

        // 2. 显式 modelFamilies.ewe.profile 优先于顶层 default_ewe_profile
        fs::write(
            &user_settings,
            r#"{
                "default_ewe_profile": "codex-acp",
                "modelFamilies": {
                    "ewe": { "profile": "claude-code-acp" }
                }
            }"#,
        )
        .unwrap();
        store.force_reload();
        let merged = store.merged_families(None, None, false, None);
        assert_eq!(merged["ewe"].0.profile.as_deref(), Some("claude-code-acp"));

        // 3. 通过 upsert_family 重设为 None（自动）时同步清理顶层 shorthand，避免旧配置回弹
        let mut spec = builtin_model_families().remove("ewe").unwrap();
        spec.profile = None;
        store
            .upsert_family("user", None, None, false, "ewe", spec, None)
            .unwrap();
        let merged = store.merged_families(None, None, false, None);
        assert_eq!(merged["ewe"].0.profile, None);
        let raw: Value = serde_json::from_str(&fs::read_to_string(&user_settings).unwrap()).unwrap();
        assert!(raw.get("default_ewe_profile").is_none());

        // 4. ModelCatalogStore::is_remote_machine 正确识别本机 machine_id
        let mut cat = ModelCatalogStore::new();
        cat.set_local_machine_id(Some("m_01JQTESTLOCAL".into()));
        assert!(!cat.is_remote_machine(None));
        assert!(!cat.is_remote_machine(Some("local")));
        assert!(!cat.is_remote_machine(Some("m_01JQTESTLOCAL")));
        assert!(cat.is_remote_machine(Some("m_REMOTE_NODE")));

        let _ = fs::remove_dir_all(&dir);
    }
}
