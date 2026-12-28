//! Workspace 状态机：
//! - 持久化 `[Chat | Code]` 模式与每个 Thread 独立的侧栏/抽屉记忆（`state_dir/workspace.json`）
//! - 组合键解析 `PanelSlot` 配方（Bot frontmatter `workspace_side` > `profiles["{scope}:{thread_type}"]` > `profiles["{scope}"]` > `profiles["{thread_type}"]` > `profiles["default"]`）
//! - 维护 50 步 `<` / `>` 会话与主视图浏览历史栈
//! - 管理纯瞬态 `expanded` 与动态 Panel `payload`（绝不写回 `block.content.props`，确保 Mod 实例保活）

use crate::layout::{LayoutDocument, LayoutNode, PanelSlotPanelRef, PanelSlotProfile};
use anyhow::{Result, bail};
use ewe_core::bot::BotWorkspaceSideSpec;
use ewe_core::copy_store::write_atomic;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_SIDE_SLOT_ID: &str = "workspace-side";
pub const PRIMARY_STACK_ID: &str = "workspace-primary";
pub const DETAILS_BLOCK_ID: &str = "pane-details";
pub const LAUNCHER_BLOCK_ID: &str = "panel-launcher";
pub const LAUNCHER_MOD_KEY: &str = "frame/panel-launcher";
const MAX_HISTORY_ENTRIES: usize = 50;

fn default_true() -> bool {
    true
}

fn default_mode() -> String {
    "chat".to_string()
}

/// 顶栏主工作台模式（单窗口三态：普通 Chat / Code 与 @ewe Studio）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    #[default]
    Chat,
    Code,
    Ewe,
}

impl WorkspaceMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "chat" => Some(Self::Chat),
            "code" => Some(Self::Code),
            "ewe" | "studio" => Some(Self::Ewe),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Code => "code",
            Self::Ewe => "ewe",
        }
    }
}

/// 从 Panel Mod 的 `mod.json` 中提取的自身元信息（单向声明，不反写所属对话类型）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PanelMetadata {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
    #[serde(default = "default_true")]
    pub expandable: bool,
}

impl PanelMetadata {
    pub fn fallback(mod_name: &str) -> Self {
        let title = mod_name
            .split(['-', '_', '/'])
            .filter(|seg| !seg.is_empty())
            .map(|seg| {
                let mut chars = seg.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        Self {
            id: mod_name.to_string(),
            title: if title.is_empty() {
                mod_name.to_string()
            } else {
                title
            },
            icon: None,
            shortcut: None,
            expandable: true,
        }
    }
}

/// 平台层在 `AgentManager` 或窗口尺寸变更时推入的轻量上下文快照。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceContextSnapshot {
    #[serde(default)]
    pub active_conversation_id: Option<String>,
    #[serde(default = "default_session_scope")]
    pub session_scope: String,
    #[serde(default)]
    pub has_project: bool,
    #[serde(default = "default_thread_type")]
    pub thread_type: String,
    #[serde(default)]
    pub active_bot_tag: Option<String>,
    #[serde(default)]
    pub has_subagents: bool,
    #[serde(default)]
    pub capability_tags: Vec<String>,
    #[serde(default)]
    pub bot_workspace_side: Option<BotWorkspaceSideSpec>,
    #[serde(default)]
    pub active_title: String,
    /// `"none"` | `"working"` | `"waiting"`
    #[serde(default = "default_nav_dot")]
    pub nav_dot: String,
    #[serde(default)]
    pub known_conversation_ids: Vec<String>,
    #[serde(default = "default_viewport_width")]
    pub viewport_width: f32,
    #[serde(default)]
    pub chrome_inset_left: f32,
    #[serde(default)]
    pub chrome_inset_right: f32,
}

fn default_session_scope() -> String {
    "chat".to_string()
}

fn default_thread_type() -> String {
    "chat".to_string()
}

fn default_nav_dot() -> String {
    "none".to_string()
}

fn default_viewport_width() -> f32 {
    1440.0
}

impl Default for WorkspaceContextSnapshot {
    fn default() -> Self {
        Self {
            active_conversation_id: None,
            session_scope: default_session_scope(),
            has_project: false,
            thread_type: default_thread_type(),
            active_bot_tag: None,
            has_subagents: false,
            capability_tags: Vec::new(),
            bot_workspace_side: None,
            active_title: "ewe".to_string(),
            nav_dot: default_nav_dot(),
            known_conversation_ids: Vec::new(),
            viewport_width: default_viewport_width(),
            chrome_inset_left: 0.0,
            chrome_inset_right: 0.0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationWorkspaceMemory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_open: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details_open: Option<bool>,
    #[serde(default)]
    pub open_tabs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_panel_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedWorkspaceState {
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_mode")]
    pub last_regular_mode: String,
    #[serde(default)]
    pub conversations: HashMap<String, ConversationWorkspaceMemory>,
}

impl Default for PersistedWorkspaceState {
    fn default() -> Self {
        Self {
            mode: default_mode(),
            last_regular_mode: default_mode(),
            conversations: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub surface: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerKind {
    Side,
    Details,
}

/// 供 `LayoutDocument::compile_panel_slots` 使用的纯布局编译指令。
#[derive(Debug, Clone)]
pub struct CompiledPanelSlot {
    pub open: bool,
    pub expanded: bool,
    pub active_block_id: String,
    pub panels: Vec<(String, Value)>,
}

/// `v1.workspace.panels.list` 与 `v1.workspace.panels.changed` 的统一载荷。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacePanelsSnapshot {
    pub slot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub panels: Vec<PanelMetadata>,
    pub open_tabs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_panel_id: Option<String>,
    pub open: bool,
    pub expanded: bool,
    pub can_expand: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}

pub struct WorkspaceState {
    state_path: PathBuf,
    persisted: PersistedWorkspaceState,
    pub context: WorkspaceContextSnapshot,
    panel_catalog: HashMap<String, PanelMetadata>,
    /// 瞬态铺满状态（绝不持久化，切换 Thread/Surface 或不可展开 Panel 时自动归零）
    pub expanded: bool,
    /// 最近打开的右侧抽屉，用于在 `960..1360` 断点下裁决 Details 与 Side 的互斥
    pub last_opened_drawer: DrawerKind,
    /// 每个 `(slot, panelId)` 当前动态载荷（经 `v1.workspace.panels.changed` 下发，绝不写入 `block.content.props`）
    payloads: HashMap<(String, String), Value>,
    /// 50 步 `<` / `>` 浏览历史栈
    history: Vec<HistoryEntry>,
    history_cursor: Option<usize>,
    /// 是否正在执行 `history.go`（防止回放时二次入栈）
    navigating_history: bool,
}

impl WorkspaceState {
    pub fn load(state_dir: &Path, panel_catalog: HashMap<String, PanelMetadata>) -> Self {
        let state_path = state_dir.join("workspace.json");
        let persisted = fs::read_to_string(&state_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<PersistedWorkspaceState>(&raw).ok())
            .map(|mut st| {
                st.mode = WorkspaceMode::parse(&st.mode)
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_else(default_mode);
                st.last_regular_mode = match st.last_regular_mode.as_str() {
                    "code" => "code".to_string(),
                    "chat" => "chat".to_string(),
                    _ => {
                        if st.mode == "code" {
                            "code".to_string()
                        } else {
                            default_mode()
                        }
                    }
                };
                if st.mode == "chat" || st.mode == "code" {
                    st.last_regular_mode = st.mode.clone();
                } else {
                    // 启动时默认进入普通模式（Chat / Code），不直接停留在 Studio（ewe）
                    st.mode = st.last_regular_mode.clone();
                }
                st
            })
            .unwrap_or_default();

        Self {
            state_path,
            persisted,
            context: WorkspaceContextSnapshot::default(),
            panel_catalog,
            expanded: false,
            last_opened_drawer: DrawerKind::Side,
            payloads: HashMap::new(),
            history: vec![HistoryEntry {
                surface: "pane-chat".to_string(),
                conversation_id: None,
            }],
            history_cursor: Some(0),
            navigating_history: false,
        }
    }

    pub fn set_panel_catalog(&mut self, catalog: HashMap<String, PanelMetadata>) {
        self.panel_catalog = catalog;
    }

    pub fn mode(&self) -> &str {
        &self.persisted.mode
    }

    pub fn previous_regular_mode(&self) -> &str {
        if self.persisted.last_regular_mode == "code" {
            "code"
        } else {
            "chat"
        }
    }

    pub fn set_mode(&mut self, mode: &str) -> Result<String> {
        let Some(parsed) = WorkspaceMode::parse(mode) else {
            bail!("workspace mode 仅支持 \"chat\"、\"code\" 或 \"ewe\"，收到: {mode}");
        };
        let normalized = parsed.as_str().to_string();
        let mut changed = false;
        if self.persisted.mode != normalized {
            self.persisted.mode = normalized.clone();
            changed = true;
        }
        if matches!(parsed, WorkspaceMode::Chat | WorkspaceMode::Code)
            && self.persisted.last_regular_mode != normalized
        {
            self.persisted.last_regular_mode = normalized;
            changed = true;
        }
        if changed {
            let _ = self.persist();
        }
        Ok(self.persisted.mode.clone())
    }

    pub fn toggle_mode(&mut self) -> Result<String> {
        let next = match self.persisted.mode.as_str() {
            "ewe" => self.previous_regular_mode().to_string(),
            "code" => "chat".to_string(),
            _ => "code".to_string(),
        };
        self.set_mode(&next)
    }

    fn conv_key(&self) -> String {
        self.context
            .active_conversation_id
            .clone()
            .unwrap_or_else(|| "__default__".to_string())
    }

    fn persist(&self) -> Result<()> {
        if let Some(parent) = self.state_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_vec_pretty(&self.persisted)?;
        write_atomic(&self.state_path, &body)?;
        Ok(())
    }

    /// 推入最新业务/视口上下文；若切换了激活 Thread，则退出 `expanded` 并记录浏览历史。
    pub fn update_context(
        &mut self,
        next: WorkspaceContextSnapshot,
        active_surface: &str,
    ) -> bool {
        let conv_changed = self.context.active_conversation_id != next.active_conversation_id;
        let changed = self.context != next;

        if !next.known_conversation_ids.is_empty() {
            self.prune_deleted_conversations(&next.known_conversation_ids);
        }

        self.context = next;

        if conv_changed {
            self.expanded = false;
            if active_surface == "pane-chat" {
                self.record_history(
                    "pane-chat".to_string(),
                    self.context.active_conversation_id.clone(),
                );
            }
        }
        changed
    }

    pub fn on_surface_changed(&mut self, surface: &str) {
        if surface != "pane-chat" {
            self.expanded = false;
        }
        let conv_id = if surface == "pane-chat" {
            self.context.active_conversation_id.clone()
        } else {
            None
        };
        self.record_history(surface.to_string(), conv_id);
    }

    fn record_history(&mut self, surface: String, conversation_id: Option<String>) {
        if self.navigating_history {
            return;
        }
        let entry = HistoryEntry {
            surface,
            conversation_id,
        };
        if let Some(cursor) = self.history_cursor {
            if self.history.get(cursor) == Some(&entry) {
                return;
            }
            // 首次初始化时若仅有空 conversationId 的 pane-chat 占位项，直接原地替换
            if self.history.len() == 1
                && cursor == 0
                && self.history[0].surface == "pane-chat"
                && self.history[0].conversation_id.is_none()
                && entry.surface == "pane-chat"
            {
                self.history[0] = entry;
                return;
            }
            self.history.truncate(cursor + 1);
        }
        self.history.push(entry);
        if self.history.len() > MAX_HISTORY_ENTRIES {
            let overflow = self.history.len() - MAX_HISTORY_ENTRIES;
            self.history.drain(0..overflow);
        }
        self.history_cursor = Some(self.history.len().saturating_sub(1));
    }

    fn prune_deleted_conversations(&mut self, known_ids: &[String]) {
        let known: HashSet<&str> = known_ids.iter().map(String::as_str).collect();
        let mut cursor = self.history_cursor.unwrap_or(0);
        let mut next = Vec::with_capacity(self.history.len());
        let mut new_cursor: Option<usize> = None;

        for (idx, entry) in self.history.iter().enumerate() {
            let keep = match &entry.conversation_id {
                Some(cid) => known.contains(cid.as_str()),
                None => true,
            };
            if keep {
                if next.last() != Some(entry) {
                    next.push(entry.clone());
                }
                if idx <= cursor {
                    new_cursor = Some(next.len().saturating_sub(1));
                }
            }
        }
        if next.is_empty() {
            next.push(HistoryEntry {
                surface: "pane-chat".to_string(),
                conversation_id: None,
            });
            cursor = 0;
        } else {
            cursor = new_cursor.unwrap_or(0).min(next.len().saturating_sub(1));
        }
        self.history = next;
        self.history_cursor = Some(cursor);

        // 同时清理已删除 Thread 的持久化抽屉记忆（保留 __default__）
        let before = self.persisted.conversations.len();
        self.persisted
            .conversations
            .retain(|k, _| k == "__default__" || known.contains(k.as_str()));
        if self.persisted.conversations.len() != before {
            let _ = self.persist();
        }
    }

    pub fn can_go_back(&self) -> bool {
        self.history_cursor.is_some_and(|c| c > 0)
    }

    pub fn can_go_forward(&self) -> bool {
        self.history_cursor
            .is_some_and(|c| c + 1 < self.history.len())
    }

    pub fn step_history(&mut self, delta: i32) -> Option<HistoryEntry> {
        let cursor = self.history_cursor?;
        let target = if delta < 0 {
            cursor.checked_sub(delta.unsigned_abs() as usize)?
        } else if delta > 0 {
            let idx = cursor.checked_add(delta as usize)?;
            if idx < self.history.len() {
                idx
            } else {
                return None;
            }
        } else {
            return self.history.get(cursor).cloned();
        };
        self.history_cursor = Some(target);
        self.history.get(target).cloned()
    }

    pub fn begin_history_navigation(&mut self) {
        self.navigating_history = true;
    }

    pub fn end_history_navigation(&mut self) {
        self.navigating_history = false;
    }

    /// 按组合键优先级解析 `PanelSlot` 当前生效配方：
    /// Bot frontmatter `workspace_side` > `profiles["{scope}:{thread_type}"]` > `profiles["{scope}"]` > `profiles["{thread_type}"]` > `profiles["default"]`
    pub fn resolve_profile(&self, authored: &LayoutDocument, slot_id: &str) -> PanelSlotProfile {
        if let Some(bot_spec) = &self.context.bot_workspace_side {
            return PanelSlotProfile {
                default_open: bot_spec.default_open,
                default_panel: bot_spec.default_panel.clone(),
                panels: bot_spec
                    .panels
                    .iter()
                    .map(|p| PanelSlotPanelRef {
                        mod_name: p.mod_name.clone(),
                        when: p.when.clone(),
                        props: p.props.clone(),
                    })
                    .collect(),
            };
        }
        let Some(LayoutNode::PanelSlot { profiles, .. }) = authored.find_panel_slot(slot_id) else {
            return PanelSlotProfile::default();
        };
        let scope = if self.context.session_scope.trim().is_empty() {
            self.persisted.mode.as_str()
        } else {
            self.context.session_scope.as_str()
        };
        let composite_key = format!("{}:{}", scope, self.context.thread_type);
        profiles
            .get(&composite_key)
            .or_else(|| profiles.get(scope))
            .or_else(|| profiles.get(&self.context.thread_type))
            .or_else(|| profiles.get("default"))
            .cloned()
            .unwrap_or_default()
    }

    fn eval_when(&self, when: Option<&str>) -> bool {
        let Some(expr) = when.map(str::trim).filter(|s| !s.is_empty()) else {
            return true;
        };
        if expr == "hasSubagents" {
            return self.context.has_subagents;
        }
        if expr == "hasProject" {
            return self.context.has_project;
        }
        if let Some(tag) = expr.strip_prefix("cap:") {
            return self.context.capability_tags.iter().any(|t| t == tag);
        }
        if let Some(mode) = expr.strip_prefix("mode:") {
            return self.persisted.mode == mode;
        }
        true
    }

    pub fn resolve_panel_refs(
        &self,
        authored: &LayoutDocument,
        slot_id: &str,
    ) -> (PanelSlotProfile, Vec<PanelSlotPanelRef>) {
        let profile = self.resolve_profile(authored, slot_id);
        let mem = self.persisted.conversations.get(&self.conv_key());
        let mut out = Vec::new();
        let mut seen = HashSet::new();

        for pref in &profile.panels {
            let explicitly_open = mem.is_some_and(|m| m.open_tabs.contains(&pref.mod_name));
            if (self.eval_when(pref.when.as_deref()) || explicitly_open)
                && seen.insert(pref.mod_name.clone())
            {
                out.push(pref.clone());
            }
        }
        // 兼容显式通过 panel.open 打开的非配方内 panel（例如 `subagent-pane` 在无 subagent 时由用户点开）
        if let Some(m) = mem {
            for tab in &m.open_tabs {
                if seen.insert(tab.clone()) {
                    out.push(PanelSlotPanelRef {
                        mod_name: tab.clone(),
                        when: None,
                        props: Value::Null,
                    });
                }
            }
        }
        (profile, out)
    }

    pub fn panel_meta(&self, mod_name: &str) -> PanelMetadata {
        self.panel_catalog
            .get(mod_name)
            .cloned()
            .unwrap_or_else(|| PanelMetadata::fallback(mod_name))
    }

    pub fn raw_side_open(&self, authored: &LayoutDocument, slot_id: &str) -> bool {
        let key = self.conv_key();
        if let Some(explicit) = self
            .persisted
            .conversations
            .get(&key)
            .and_then(|m| m.side_open)
        {
            return explicit;
        }
        let profile = self.resolve_profile(authored, slot_id);
        profile.default_open
    }

    pub fn raw_details_open(&self) -> bool {
        let key = self.conv_key();
        self.persisted
            .conversations
            .get(&key)
            .and_then(|m| m.details_open)
            .unwrap_or(false)
    }

    pub fn set_details_open(&mut self, open: bool) -> bool {
        let key = self.conv_key();
        let mem = self.persisted.conversations.entry(key).or_default();
        mem.details_open = Some(open);
        if open {
            self.last_opened_drawer = DrawerKind::Details;
        }
        let _ = self.persist();
        open
    }

    pub fn toggle_details(&mut self, currently_visible: bool) -> bool {
        self.set_details_open(!currently_visible)
    }

    pub fn open_panel(
        &mut self,
        authored: &LayoutDocument,
        slot_id: &str,
        panel_id: Option<&str>,
        payload: Option<Value>,
        expanded: Option<bool>,
    ) {
        let (profile, resolved_refs) = self.resolve_panel_refs(authored, slot_id);
        let key = self.conv_key();
        let mem = self.persisted.conversations.entry(key).or_default();
        mem.side_open = Some(true);
        self.last_opened_drawer = DrawerKind::Side;

        if let Some(pid) = panel_id.filter(|s| !s.trim().is_empty()) {
            let pid = pid.trim().to_string();
            if !mem.open_tabs.contains(&pid) {
                mem.open_tabs.push(pid.clone());
            }
            mem.active_panel_id = Some(pid.clone());
            if let Some(p) = payload {
                self.payloads.insert((slot_id.to_string(), pid.clone()), p);
            }
            if let Some(exp) = expanded {
                let expandable = self.panel_catalog.get(&pid).map(|m| m.expandable).unwrap_or(true);
                self.expanded = exp && expandable;
            } else if !self.panel_catalog.get(&pid).map(|m| m.expandable).unwrap_or(true) {
                self.expanded = false;
            }
        } else {
            // 省略 panelId：恢复上次活跃 Tab，若无则取配方 defaultPanel（否则保持空态启动器）
            if mem.active_panel_id.is_none() {
                if let Some(def_panel) = profile.default_panel.as_deref()
                    && resolved_refs.iter().any(|r| r.mod_name == def_panel)
                {
                    if !mem.open_tabs.contains(&def_panel.to_string()) {
                        mem.open_tabs.push(def_panel.to_string());
                    }
                    mem.active_panel_id = Some(def_panel.to_string());
                } else if let Some(first_tab) = mem.open_tabs.first().cloned() {
                    mem.active_panel_id = Some(first_tab);
                }
            }
            if let Some(exp) = expanded {
                self.expanded = exp;
            }
        }

        let _ = self.persist();
    }

    pub fn close_panel(&mut self, slot_id: &str, panel_id: Option<&str>) {
        let key = self.conv_key();
        let mem = self.persisted.conversations.entry(key).or_default();
        if let Some(pid) = panel_id.filter(|s| !s.trim().is_empty()) {
            // 显式关闭侧栏内标签页视为已操作过侧栏，避免后续 panels_snapshot 重新补回默认面板
            if mem.side_open.is_none() {
                mem.side_open = Some(true);
            }
            mem.open_tabs.retain(|t| t != pid);
            self.payloads.remove(&(slot_id.to_string(), pid.to_string()));
            if mem.active_panel_id.as_deref() == Some(pid) {
                mem.active_panel_id = mem.open_tabs.last().cloned();
                if mem.active_panel_id.is_none() {
                    self.expanded = false;
                }
            }
        } else {
            mem.side_open = Some(false);
            self.expanded = false;
        }
        let _ = self.persist();
    }

    pub fn set_expanded(
        &mut self,
        authored: &LayoutDocument,
        slot_id: &str,
        expanded: bool,
        active_surface: &str,
    ) -> bool {
        if !expanded || active_surface != "pane-chat" {
            self.expanded = false;
            return false;
        }
        let snap = self.panels_snapshot(authored, slot_id, active_surface, None);
        if snap.can_expand {
            self.expanded = true;
            let key = self.conv_key();
            let mem = self.persisted.conversations.entry(key).or_default();
            mem.side_open = Some(true);
            if mem.active_panel_id.is_none() {
                mem.active_panel_id = snap.active_panel_id.clone();
            }
            if mem.open_tabs.is_empty() && !snap.open_tabs.is_empty() {
                mem.open_tabs = snap.open_tabs.clone();
            }
            self.last_opened_drawer = DrawerKind::Side;
            let _ = self.persist();
        } else {
            self.expanded = false;
        }
        self.expanded
    }

    pub fn toggle_side(
        &mut self,
        authored: &LayoutDocument,
        slot_id: &str,
        currently_visible: bool,
    ) {
        if currently_visible {
            self.close_panel(slot_id, None);
        } else {
            self.open_panel(authored, slot_id, None, None, None);
        }
    }

    /// 计算当前 `PanelSlot` 快照（供 RPC、`v1.workspace.panels.changed` 与 `TopChromeViewModel` 共享）。
    pub fn panels_snapshot(
        &self,
        authored: &LayoutDocument,
        slot_id: &str,
        active_surface: &str,
        effective_open_override: Option<bool>,
    ) -> WorkspacePanelsSnapshot {
        let (profile, resolved_refs) = self.resolve_panel_refs(authored, slot_id);
        let panels: Vec<PanelMetadata> = resolved_refs
            .iter()
            .map(|r| self.panel_meta(&r.mod_name))
            .collect();
        let valid_ids: HashSet<&str> = panels.iter().map(|p| p.id.as_str()).collect();

        let mem = self.persisted.conversations.get(&self.conv_key());
        let mut open_tabs: Vec<String> = mem
            .map(|m| {
                m.open_tabs
                    .iter()
                    .filter(|id| valid_ids.contains(id.as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let mut active_panel_id = mem
            .and_then(|m| m.active_panel_id.as_deref())
            .filter(|id| valid_ids.contains(*id))
            .map(str::to_string);

        // 若该会话尚未显式操作过侧栏（side_open 为 None，即使此前开关过 Details），且配方声明了 defaultPanel，则初始化为 defaultPanel
        if mem.and_then(|m| m.side_open).is_none()
            && let Some(def_panel) = profile.default_panel.as_deref()
            && valid_ids.contains(def_panel)
        {
            open_tabs.push(def_panel.to_string());
            active_panel_id = Some(def_panel.to_string());
        } else if let Some(active) = active_panel_id.as_ref()
            && !open_tabs.contains(active)
        {
            open_tabs.push(active.clone());
        }

        let base_open = if active_surface != "pane-chat" {
            false
        } else {
            self.raw_side_open(authored, slot_id)
        };
        let open = effective_open_override.unwrap_or(base_open);

        let can_expand = open
            && active_surface == "pane-chat"
            && active_panel_id.as_deref().is_some_and(|pid| {
                panels
                    .iter()
                    .find(|p| p.id == pid)
                    .is_some_and(|p| p.expandable)
            });

        let expanded = self.expanded && can_expand;
        let payload = active_panel_id
            .as_ref()
            .and_then(|pid| self.payloads.get(&(slot_id.to_string(), pid.clone())).cloned());

        WorkspacePanelsSnapshot {
            slot: slot_id.to_string(),
            conversation_id: self.context.active_conversation_id.clone(),
            panels,
            open_tabs,
            active_panel_id,
            open,
            expanded,
            can_expand,
            payload,
        }
    }

    pub fn compile_panel_slot(
        &self,
        authored: &LayoutDocument,
        slot_id: &str,
        active_surface: &str,
        effective_open: bool,
        effective_expanded: bool,
    ) -> CompiledPanelSlot {
        let (_, resolved_refs) = self.resolve_panel_refs(authored, slot_id);
        let snap = self.panels_snapshot(authored, slot_id, active_surface, Some(effective_open));
        let active_block_id = snap
            .active_panel_id
            .as_deref()
            .map(|pid| format!("panel-{pid}"))
            .unwrap_or_else(|| LAUNCHER_BLOCK_ID.to_string());
        let panels = resolved_refs
            .into_iter()
            .map(|r| {
                let props = if r.props.is_object() {
                    r.props
                } else {
                    json!({})
                };
                (r.mod_name, props)
            })
            .collect();

        CompiledPanelSlot {
            open: effective_open,
            expanded: effective_expanded,
            active_block_id,
            panels,
        }
    }
}

/// 扫描 `mods_dir` 下所有 `mod.json`，提取声明了 `"panel": { ... }` 的 Panel 元信息。
pub fn scan_panel_catalog(mods_dirs: &[&Path]) -> HashMap<String, PanelMetadata> {
    let mut catalog = HashMap::new();
    for dir in mods_dirs {
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(key) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if key.starts_with('.') {
                continue;
            }
            let manifest_path = if path.join("extension.json").is_file() {
                path.join("extension.json")
            } else {
                path.join("mod.json")
            };
            let Ok(raw) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if let Some(panel) = val.get("panel").and_then(Value::as_object) {
                let title = panel
                    .get("title")
                    .and_then(Value::as_str)
                    .or_else(|| val.get("name").and_then(Value::as_str))
                    .unwrap_or(key)
                    .to_string();
                let icon = panel
                    .get("icon")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let shortcut = panel
                    .get("shortcut")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let expandable = panel
                    .get("expandable")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                catalog.insert(
                    key.to_string(),
                    PanelMetadata {
                        id: key.to_string(),
                        title,
                        icon,
                        shortcut,
                        expandable,
                    },
                );
            }
        }
    }
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn toggling_details_preserves_default_side_panel_in_ewe_session() {
        let state_dir = std::env::temp_dir().join(format!(
            "ewe-ws-details-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&state_dir).unwrap();
        let authored: LayoutDocument =
            serde_json::from_str(include_str!("../../../defaults/layouts/main.json")).unwrap();
        let defaults_exts = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../defaults/extensions");
        let catalog = scan_panel_catalog(&[defaults_exts.as_path()]);

        let mut ws = WorkspaceState::load(&state_dir, catalog);
        ws.update_context(
            WorkspaceContextSnapshot {
                active_conversation_id: Some("conv-ewe-1".into()),
                session_scope: "ewe".into(),
                thread_type: "ewe".into(),
                active_bot_tag: Some("ewe".into()),
                ..Default::default()
            },
            "pane-chat",
        );

        // 1. 进入未操作过侧栏的 @ewe 会话：默认打开侧栏且激活 activity 面板
        let initial = ws.panels_snapshot(&authored, "workspace-side", "pane-chat", None);
        assert!(initial.open);
        assert_eq!(initial.active_panel_id.as_deref(), Some("activity"));
        assert_eq!(initial.open_tabs, vec!["activity"]);

        // 2. 打开再关闭 Details：不得覆盖或清空侧栏默认的 activity 面板
        ws.set_details_open(true);
        let after_open_details = ws.panels_snapshot(&authored, "workspace-side", "pane-chat", None);
        assert!(after_open_details.open);
        assert_eq!(
            after_open_details.active_panel_id.as_deref(),
            Some("activity"),
            "toggling Details must not reset default side panel to blank launcher"
        );
        assert_eq!(after_open_details.open_tabs, vec!["activity"]);

        ws.set_details_open(false);
        let after_close_details =
            ws.panels_snapshot(&authored, "workspace-side", "pane-chat", None);
        assert_eq!(
            after_close_details.active_panel_id.as_deref(),
            Some("activity")
        );

        // 3. 显式关闭默认 activity 标签页后，应停留在空白启动器，不被自动补回
        ws.close_panel("workspace-side", Some("activity"));
        let after_close_tab = ws.panels_snapshot(&authored, "workspace-side", "pane-chat", None);
        assert!(after_close_tab.open);
        assert!(after_close_tab.active_panel_id.is_none());
        assert!(after_close_tab.open_tabs.is_empty());

        let _ = fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn composite_scope_profile_resolves_code_with_project_without_conflicting_with_chat_project() {
        let state_dir = std::env::temp_dir().join(format!(
            "ewe-ws-composite-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&state_dir).unwrap();
        let authored: LayoutDocument =
            serde_json::from_str(include_str!("../../../defaults/layouts/main.json")).unwrap();
        let defaults_exts = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../defaults/extensions");
        let catalog = scan_panel_catalog(&[defaults_exts.as_path()]);

        let mut ws = WorkspaceState::load(&state_dir, catalog);
        // 1. Code session bound to a Project -> resolves `code` profile (toolbox + memory via hasProject)
        ws.set_mode("code").unwrap();
        ws.update_context(
            WorkspaceContextSnapshot {
                active_conversation_id: Some("conv-code-proj".into()),
                session_scope: "code".into(),
                has_project: true,
                thread_type: "project".into(),
                ..Default::default()
            },
            "pane-chat",
        );
        let code_snap = ws.panels_snapshot(&authored, "workspace-side", "pane-chat", None);
        let code_ids: Vec<&str> = code_snap.panels.iter().map(|p| p.id.as_str()).collect();
        assert!(code_ids.contains(&"toolbox"), "code profile must include toolbox: {code_ids:?}");
        assert!(code_ids.contains(&"memory"), "code+project must include memory: {code_ids:?}");

        // 2. Chat session bound to a Project -> resolves `chat:project` profile (memory, NO toolbox unless artifacts)
        ws.set_mode("chat").unwrap();
        ws.update_context(
            WorkspaceContextSnapshot {
                active_conversation_id: Some("conv-chat-proj".into()),
                session_scope: "chat".into(),
                has_project: true,
                thread_type: "project".into(),
                ..Default::default()
            },
            "pane-chat",
        );
        let chat_snap = ws.panels_snapshot(&authored, "workspace-side", "pane-chat", None);
        let chat_ids: Vec<&str> = chat_snap.panels.iter().map(|p| p.id.as_str()).collect();
        assert!(!chat_ids.contains(&"toolbox"), "chat:project without artifacts should not include toolbox: {chat_ids:?}");
        assert!(chat_ids.contains(&"memory"), "chat:project must include memory: {chat_ids:?}");

        let _ = fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn studio_ewe_mode_remembers_previous_regular_mode_and_toggles_back() {
        let state_dir = std::env::temp_dir().join(format!(
            "ewe-ws-studio-mode-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&state_dir).unwrap();
        let mut ws = WorkspaceState::load(&state_dir, HashMap::new());
        assert_eq!(ws.mode(), "chat");
        assert_eq!(ws.previous_regular_mode(), "chat");

        assert_eq!(ws.set_mode("code").unwrap(), "code");
        assert_eq!(ws.previous_regular_mode(), "code");

        assert_eq!(ws.set_mode("ewe").unwrap(), "ewe");
        assert_eq!(ws.previous_regular_mode(), "code");

        // Toggling out of Studio returns to the previous regular mode (code)
        assert_eq!(ws.toggle_mode().unwrap(), "code");
        assert_eq!(ws.mode(), "code");

        // Alias "studio" maps to "ewe" and returns to "chat" when entered from "chat"
        assert_eq!(ws.set_mode("chat").unwrap(), "chat");
        assert_eq!(ws.set_mode("studio").unwrap(), "ewe");
        assert_eq!(ws.previous_regular_mode(), "chat");

        // Reloading from disk after exiting in Studio always starts in the normal mode
        let reloaded = WorkspaceState::load(&state_dir, HashMap::new());
        assert_eq!(reloaded.mode(), "chat");

        assert_eq!(ws.toggle_mode().unwrap(), "chat");

        let _ = fs::remove_dir_all(&state_dir);
    }
}
