//! 跨端 UI 壳层核心状态机（`ShellEngine`）：
//! - 管理布局声明文件（`$XDG_CONFIG_HOME/ewe/layouts/*.json`，热重载 + `last_good` 回滚 + 编辑器保存）
//! - 独立持久化用户交互状态（`$XDG_STATE_HOME/ewe/layouts/<name>.json`）
//! - 独立托管跨布局框架级界面（`$XDG_DATA_HOME/ewe/frame/*`，如 palette 命令面板与 settings 设置页）
//! - 统一管理主题（三级优先级解析 + 23 语义 Token 自动推导）、`settings.json` 与 `keys.json`
//! - 变更后自动同步到共享 `LiveSnapshotStore`

use crate::{
    chrome::{TopChromeViewModel, build_top_chrome},
    keys::KeysConfig,
    layout::{LayoutClickState, LayoutDocument},
    theme::{Appearance, ResolvedTheme, SettingsConfig, ThemeFile, ThemeSpec, builtin_themes},
    workspace::{
        DEFAULT_SIDE_SLOT_ID, HistoryEntry, PRIMARY_STACK_ID, WorkspaceContextSnapshot,
        WorkspacePanelsSnapshot, WorkspaceState, scan_panel_catalog,
    },
};
use anyhow::{Context, Result, bail};
use ewe_core::{
    copy_store::write_atomic,
    host::CommandInvocation,
    model_families::{SettingsFileLock, new_settings_file_lock, patch_settings_json_atomic},
    snapshot::{LiveSnapshotStore, topics},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellStateSnapshot {
    pub active_layout: String,
    pub theme_name: String,
    pub theme_source: String,
    pub is_dark: bool,
    pub available_themes: Vec<String>,
    pub available_frame_screens: Vec<String>,
    pub active_frame_screen: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_frame_params: Option<Value>,
    pub focused_pane_id: Option<String>,
    pub navigator_hidden: bool,
    pub side_open: bool,
    pub details_open: bool,
    pub workspace_mode: String,
    #[serde(default)]
    pub active_stacks: HashMap<String, String>,
    pub layout_options: HashMap<String, Value>,
    pub has_click_state: bool,
    pub last_error: Option<String>,
}

pub struct ShellEngine {
    pub config_dir: PathBuf,
    /// 开发仓库默认界面时，只有源码编辑器能写配置，宿主交互不回写。
    pub read_only_config: bool,
    pub state_dir: PathBuf,
    pub layouts: HashMap<String, LayoutDocument>,
    pub click_states: HashMap<String, LayoutClickState>,
    /// 独立于 layout 的框架级界面清单（对应 `frame/*`，已过滤 `frameOverlay == false` 的内嵌帧）
    pub frame_screens: Vec<String>,
    pub active_frame_screen: Option<String>,
    pub active_frame_params: Option<Value>,
    pub focused_pane_id: Option<String>,
    pub themes: HashMap<String, ThemeFile>,
    pub settings: SettingsConfig,
    pub settings_lock: SettingsFileLock,
    pub system_is_dark: bool,
    pub active_layout_name: String,
    pub keys: KeysConfig,
    pub workspace: WorkspaceState,
    pub last_error: Option<String>,
    pub snapshots: Arc<Mutex<LiveSnapshotStore>>,
}

/// 单次派生的壳层视图快照：一次克隆布局、一次解析主题，避免 `sync_live_snapshot`、
/// `ModSessionGateway` 与桌面渲染热路径重复克隆布局树和重算主题配色。
#[derive(Debug, Clone)]
pub struct ShellComputedView {
    pub theme: ResolvedTheme,
    pub layout_options: HashMap<String, Value>,
    pub effective_layout: LayoutDocument,
    pub chrome: TopChromeViewModel,
    pub workspace_panels: WorkspacePanelsSnapshot,
    pub state_snapshot: ShellStateSnapshot,
}

impl ShellEngine {
    pub fn load_from_paths(
        config_dir: &Path,
        state_dir: &Path,
        frame_dir: &Path,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
    ) -> Result<Self> {
        let mut layouts = HashMap::new();
        let layouts_dir = config_dir.join("layouts");
        if layouts_dir.is_dir() {
            for entry in fs::read_dir(&layouts_dir)? {
                let path = entry?.path();
                if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                    let raw = fs::read_to_string(&path)?;
                    let doc: LayoutDocument = serde_json::from_str(&raw)
                        .with_context(|| format!("解析布局失败: {}", path.display()))?;
                    doc.validate()?;
                    layouts.insert(doc.name.clone(), doc);
                }
            }
        }
        if layouts.is_empty() {
            bail!("未在 {} 找到有效布局文件", layouts_dir.display());
        }

        let mut frame_screens = Vec::new();
        let effective_frame_dir = if frame_dir.is_dir() {
            frame_dir.to_path_buf()
        } else {
            config_dir.join("frame")
        };
        if effective_frame_dir.is_dir() {
            for entry in fs::read_dir(&effective_frame_dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                        if name.starts_with('.') {
                            continue;
                        }
                        // 过滤声明 `"frameOverlay": false` 的内嵌帧（如 `frame/panel-launcher`）
                        let manifest_path = if path.join("extension.json").is_file() {
                            path.join("extension.json")
                        } else {
                            path.join("mod.json")
                        };
                        let is_overlay = fs::read_to_string(&manifest_path)
                            .ok()
                            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                            .and_then(|v| v.get("frameOverlay").and_then(Value::as_bool))
                            .unwrap_or(true);
                        if is_overlay {
                            frame_screens.push(name.to_string());
                        }
                    }
                }
            }
            frame_screens.sort();
        }

        let mut click_states = HashMap::new();
        let layout_state_dir = state_dir.join("layouts");
        if layout_state_dir.is_dir() {
            for entry in fs::read_dir(&layout_state_dir)? {
                let path = entry?.path();
                if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        if let Ok(raw) = fs::read_to_string(&path) {
                            if let Ok(mut st) = serde_json::from_str::<LayoutClickState>(&raw) {
                                if let Some(doc) = layouts.get(stem) {
                                    st.reconcile_with_authored(doc);
                                }
                                click_states.insert(stem.to_string(), st);
                            }
                        }
                    }
                }
            }
        }

        let mut themes = builtin_themes();
        let themes_dir = config_dir.join("themes");
        if themes_dir.is_dir() {
            for entry in fs::read_dir(&themes_dir)? {
                let path = entry?.path();
                if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        let raw = fs::read_to_string(&path)?;
                        let tf: ThemeFile = serde_json::from_str(&raw)
                            .with_context(|| format!("解析主题失败: {}", path.display()))?;
                        themes.insert(stem.to_string(), tf);
                    }
                }
            }
        }

        let settings_path = config_dir.join("settings.json");
        let settings = if settings_path.exists() {
            serde_json::from_str(&fs::read_to_string(&settings_path)?)
                .with_context(|| format!("解析 settings.json 失败: {}", settings_path.display()))?
        } else {
            SettingsConfig::default()
        };

        let keys_path = config_dir.join("keys.json");
        let keys = if keys_path.exists() {
            serde_json::from_str(&fs::read_to_string(keys_path)?)?
        } else {
            KeysConfig::default()
        };

        let active_layout_name = settings
            .default_layout
            .as_deref()
            .filter(|name| layouts.contains_key(*name))
            .map(str::to_string)
            .or_else(|| layouts.contains_key("main").then(|| "main".to_string()))
            .unwrap_or_else(|| layouts.keys().next().cloned().unwrap());

        let mut mods_scan_dirs: Vec<PathBuf> = vec![config_dir.join("mods")];
        if let Some(frame_parent) = effective_frame_dir.parent() {
            let sibling_mods = frame_parent.join("mods");
            if sibling_mods != mods_scan_dirs[0] && sibling_mods.is_dir() {
                mods_scan_dirs.push(sibling_mods);
            }
            let sibling_ext = frame_parent.join("extensions");
            if sibling_ext.is_dir() {
                mods_scan_dirs.push(sibling_ext);
            }
        }
        let user_ext = config_dir.join("extensions");
        if user_ext.is_dir() {
            mods_scan_dirs.push(user_ext);
        }
        let scan_refs: Vec<&Path> = mods_scan_dirs.iter().map(PathBuf::as_path).collect();
        let panel_catalog = scan_panel_catalog(&scan_refs);
        let workspace = WorkspaceState::load(state_dir, panel_catalog);

        let mut engine = Self {
            config_dir: config_dir.to_path_buf(),
            read_only_config: false,
            state_dir: state_dir.to_path_buf(),
            layouts,
            click_states,
            frame_screens,
            active_frame_screen: None,
            active_frame_params: None,
            focused_pane_id: Some("pane-chat".into()),
            themes,
            settings,
            settings_lock: new_settings_file_lock(),
            system_is_dark: false,
            active_layout_name,
            keys,
            workspace,
            last_error: None,
            snapshots,
        };
        engine.sync_live_snapshot();
        Ok(engine)
    }

    pub fn reload_layout_file(&mut self, path: &Path) {
        let attempt = (|| -> Result<LayoutDocument> {
            let raw = fs::read_to_string(path)?;
            let doc: LayoutDocument = serde_json::from_str(&raw)?;
            doc.validate()?;
            Ok(doc)
        })();

        match attempt {
            Ok(doc) => {
                let name = doc.name.clone();
                if let Some(clicks) = self.click_states.get_mut(&name) {
                    clicks.reconcile_with_authored(&doc);
                    let _ = self.persist_click_state(&name);
                }
                self.layouts.insert(name, doc);
                self.last_error = None;
            }
            Err(err) => {
                log::warn!("布局热重载失败（已保留 last_good）: {err}");
                self.last_error = Some(format!("布局错误（已回滚）: {err}"));
            }
        }
        self.sync_live_snapshot();
    }

    /// 从内存中移除指定布局（用于未确认派生布局的失败回退或撤销）。
    pub fn remove_layout(&mut self, name: &str) -> bool {
        if name == self.active_layout_name {
            return false;
        }
        let removed = self.layouts.remove(name).is_some();
        if removed {
            self.click_states.remove(name);
            self.sync_live_snapshot();
        }
        removed
    }

    /// 响应 `config_dir` 中单个配置文件变更（`layouts/*.json` / `themes/*.json` / `settings.json` / `keys.json`）。
    pub fn reload_config_path(&mut self, path: &Path) -> bool {
        if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("json") {
            return false;
        }
        let Ok(rel) = path.strip_prefix(&self.config_dir) else {
            return false;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.starts_with("layouts/") {
            self.reload_layout_file(path);
            return true;
        }
        if rel_str.starts_with("themes/") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && let Ok(raw) = fs::read_to_string(path)
                && let Ok(tf) = serde_json::from_str::<ThemeFile>(&raw)
            {
                self.themes.insert(stem.to_string(), tf);
                self.sync_live_snapshot();
                return true;
            }
            return false;
        }
        if rel_str == "settings.json" {
            if let Ok(raw) = fs::read_to_string(path)
                && let Ok(parsed) = serde_json::from_str::<SettingsConfig>(&raw)
            {
                self.settings = parsed;
                self.sync_live_snapshot();
                return true;
            }
            return false;
        }
        if rel_str == "keys.json" {
            if let Ok(raw) = fs::read_to_string(path)
                && let Ok(parsed) = serde_json::from_str::<KeysConfig>(&raw)
            {
                self.keys = parsed;
                self.sync_live_snapshot();
                return true;
            }
            return false;
        }
        false
    }

    pub fn apply_layout_json(&mut self, raw: &str) -> Result<()> {
        if self.read_only_config {
            bail!("默认界面开发模式下请直接编辑仓库中的 layouts/*.json");
        }
        let attempt = (|| -> Result<LayoutDocument> {
            let doc: LayoutDocument = serde_json::from_str(raw)?;
            doc.validate()?;
            Ok(doc)
        })();

        match attempt {
            Ok(doc) => {
                let name = doc.name.clone();
                if let Some(clicks) = self.click_states.get_mut(&name) {
                    clicks.reconcile_with_authored(&doc);
                    let _ = self.persist_click_state(&name);
                }
                let layouts_dir = self.config_dir.join("layouts");
                fs::create_dir_all(&layouts_dir)?;
                let formatted = serde_json::to_string_pretty(&doc)?;
                write_atomic(&layouts_dir.join(format!("{name}.json")), formatted.as_bytes())?;
                self.layouts.insert(name, doc);
                self.last_error = None;
                self.sync_live_snapshot();
                Ok(())
            }
            Err(err) => {
                self.last_error = Some(format!("Layout 解析失败（已保留 last_good）: {err}"));
                self.sync_live_snapshot();
                Err(err)
            }
        }
    }

    pub fn active_layout(&self) -> &LayoutDocument {
        &self.layouts[&self.active_layout_name]
    }

    fn pre_slot_layout(&self) -> LayoutDocument {
        let opts = self.active_option_values();
        self.pre_slot_layout_with_options(&opts)
    }

    fn pre_slot_layout_with_options(&self, opts: &HashMap<String, Value>) -> LayoutDocument {
        let doc = self.active_layout();
        let clicks = self
            .click_states
            .get(&self.active_layout_name)
            .cloned()
            .unwrap_or_default();
        doc.resolve_effective(&clicks, opts)
    }

    pub fn active_primary_surface(&self) -> String {
        self.pre_slot_layout()
            .find_stack_active(PRIMARY_STACK_ID)
            .unwrap_or_else(|| "pane-chat".to_string())
    }

    pub fn chrome_view_model(&self) -> TopChromeViewModel {
        self.chrome_view_model_for_viewport(None, None, None)
    }

    pub fn chrome_view_model_for_viewport(
        &self,
        viewport_width_override: Option<f32>,
        chrome_inset_left_override: Option<f32>,
        chrome_inset_right_override: Option<f32>,
    ) -> TopChromeViewModel {
        let authored = self.active_layout();
        let pre_slot = self.pre_slot_layout();
        let active_surface = pre_slot
            .find_stack_active(PRIMARY_STACK_ID)
            .unwrap_or_else(|| "pane-chat".to_string());
        let resolved_theme = self.resolve_theme();
        build_top_chrome(
            authored,
            &pre_slot,
            &self.workspace,
            &active_surface,
            viewport_width_override,
            chrome_inset_left_override,
            chrome_inset_right_override,
            resolved_theme.is_dark,
            resolved_theme.name,
        )
    }

    /// 一次性计算主题、有效布局、顶部 Chrome、侧栏面板快照与 `ShellStateSnapshot`。
    pub fn compute_view(&self) -> ShellComputedView {
        self.compute_view_with_options(None, None, None, None)
    }

    /// 按指定视口宽度一次性计算所有壳层派生视图（用于 Web/Desktop 状态同步与缩放热路径）。
    pub fn compute_view_for_viewport(
        &self,
        viewport_width_override: Option<f32>,
    ) -> ShellComputedView {
        self.compute_view_with_options(viewport_width_override, None, None, None)
    }

    pub fn compute_view_with_options(
        &self,
        viewport_width_override: Option<f32>,
        chrome_inset_left_override: Option<f32>,
        chrome_inset_right_override: Option<f32>,
        panels_slot_id: Option<&str>,
    ) -> ShellComputedView {
        let authored = self.active_layout();
        let layout_options = self.active_option_values();
        let theme = self.resolve_theme();
        let mut effective_layout = self.pre_slot_layout_with_options(&layout_options);
        let active_surface = effective_layout
            .find_stack_active(PRIMARY_STACK_ID)
            .unwrap_or_else(|| "pane-chat".to_string());
        let chrome = build_top_chrome(
            authored,
            &effective_layout,
            &self.workspace,
            &active_surface,
            viewport_width_override,
            chrome_inset_left_override,
            chrome_inset_right_override,
            theme.is_dark,
            theme.name.clone(),
        );

        let mut compiled_slots = HashMap::new();
        if authored.find_panel_slot(DEFAULT_SIDE_SLOT_ID).is_some() {
            let effective_expanded =
                chrome.expanded || (chrome.side_overlay && chrome.side_open);
            compiled_slots.insert(
                DEFAULT_SIDE_SLOT_ID.to_string(),
                self.workspace.compile_panel_slot(
                    authored,
                    DEFAULT_SIDE_SLOT_ID,
                    &active_surface,
                    chrome.side_open,
                    effective_expanded,
                ),
            );
        }
        effective_layout.compile_workspace_layout(
            &compiled_slots,
            chrome.details_open,
            chrome.side_overlay,
        );

        let slot = panels_slot_id.unwrap_or(DEFAULT_SIDE_SLOT_ID);
        let open_override = if slot == DEFAULT_SIDE_SLOT_ID {
            Some(chrome.side_open)
        } else {
            None
        };
        let workspace_panels =
            self.workspace
                .panels_snapshot(authored, slot, &active_surface, open_override);

        let has_click_state = self
            .click_states
            .get(&self.active_layout_name)
            .map(|c| !c.is_empty())
            .unwrap_or(false);
        let active_stacks = effective_layout.collect_active_stacks();
        let state_snapshot = ShellStateSnapshot {
            active_layout: self.active_layout_name.clone(),
            theme_name: theme.name.clone(),
            theme_source: theme.source.clone(),
            is_dark: theme.is_dark,
            available_themes: self.available_themes_for_active_layout(),
            available_frame_screens: self.frame_screens.clone(),
            active_frame_screen: self.active_frame_screen.clone(),
            active_frame_params: self.active_frame_params.clone(),
            focused_pane_id: self.focused_pane_id.clone(),
            navigator_hidden: chrome.sidebar_hidden,
            side_open: chrome.side_open,
            details_open: chrome.details_open,
            workspace_mode: chrome.mode.clone(),
            active_stacks,
            layout_options: layout_options.clone(),
            has_click_state,
            last_error: self.last_error.clone(),
        };

        ShellComputedView {
            theme,
            layout_options,
            effective_layout,
            chrome,
            workspace_panels,
            state_snapshot,
        }
    }

    pub fn effective_layout(&self) -> LayoutDocument {
        self.effective_layout_for_viewport(None)
    }

    pub fn effective_layout_for_viewport(&self, viewport_width_override: Option<f32>) -> LayoutDocument {
        let authored = self.active_layout();
        let mut resolved = self.pre_slot_layout();
        let active_surface = resolved
            .find_stack_active(PRIMARY_STACK_ID)
            .unwrap_or_else(|| "pane-chat".to_string());
        let resolved_theme = self.resolve_theme();
        let chrome = build_top_chrome(
            authored,
            &resolved,
            &self.workspace,
            &active_surface,
            viewport_width_override,
            None,
            None,
            resolved_theme.is_dark,
            resolved_theme.name,
        );

        let mut compiled_slots = HashMap::new();
        if authored.find_panel_slot(DEFAULT_SIDE_SLOT_ID).is_some() {
            let effective_expanded =
                chrome.expanded || (chrome.side_overlay && chrome.side_open);
            compiled_slots.insert(
                DEFAULT_SIDE_SLOT_ID.to_string(),
                self.workspace.compile_panel_slot(
                    authored,
                    DEFAULT_SIDE_SLOT_ID,
                    &active_surface,
                    chrome.side_open,
                    effective_expanded,
                ),
            );
        }
        resolved.compile_workspace_layout(&compiled_slots, chrome.details_open, chrome.side_overlay);
        resolved
    }

    pub fn workspace_panels_snapshot(&self, slot_id: Option<&str>) -> WorkspacePanelsSnapshot {
        let authored = self.active_layout();
        let pre_slot = self.pre_slot_layout();
        let active_surface = pre_slot
            .find_stack_active(PRIMARY_STACK_ID)
            .unwrap_or_else(|| "pane-chat".to_string());
        let slot = slot_id.unwrap_or(DEFAULT_SIDE_SLOT_ID);
        let open_override = if slot == DEFAULT_SIDE_SLOT_ID {
            let resolved_theme = self.resolve_theme();
            let chrome = build_top_chrome(
                authored,
                &pre_slot,
                &self.workspace,
                &active_surface,
                None,
                None,
                None,
                resolved_theme.is_dark,
                resolved_theme.name,
            );
            Some(chrome.side_open)
        } else {
            None
        };
        self.workspace
            .panels_snapshot(authored, slot, &active_surface, open_override)
    }

    pub fn update_workspace_context(&mut self, next: WorkspaceContextSnapshot) -> bool {
        let active_surface = self.active_primary_surface();
        let changed = self.workspace.update_context(next, &active_surface);
        if changed {
            self.sync_live_snapshot();
        }
        changed
    }

    pub fn navigate_history(&mut self, delta: i32) -> Option<HistoryEntry> {
        let entry = self.workspace.step_history(delta)?;
        self.workspace.begin_history_navigation();
        if self.active_layout().find_stack_active(PRIMARY_STACK_ID).is_some() {
            let layout_name = self.active_layout_name.clone();
            let authored_active = self
                .active_layout()
                .find_stack_active(PRIMARY_STACK_ID)
                .unwrap_or_else(|| "pane-chat".to_string());
            let clicks = self.click_states.entry(layout_name.clone()).or_default();
            clicks
                .authored_stacks
                .insert(PRIMARY_STACK_ID.to_string(), authored_active);
            clicks
                .active_stacks
                .insert(PRIMARY_STACK_ID.to_string(), entry.surface.clone());
            let _ = self.persist_click_state(&layout_name);
        }
        if entry.surface != "pane-chat" {
            self.workspace.expanded = false;
        }
        self.workspace.end_history_navigation();
        self.sync_live_snapshot();
        Some(entry)
    }

    pub fn active_option_values(&self) -> HashMap<String, Value> {
        let doc = self.active_layout();
        doc.effective_option_values(self.settings.layouts.get(&self.active_layout_name))
    }

    pub fn effective_is_dark(&self) -> bool {
        match self.settings.appearance {
            Appearance::Light => false,
            Appearance::Dark => true,
            Appearance::System => self.system_is_dark,
        }
    }

    pub fn resolve_theme(&self) -> ResolvedTheme {
        let is_dark = self.effective_is_dark();
        let layout = self.active_layout();
        let clicks = self.click_states.get(&self.active_layout_name);

        let (spec, source) = if let Some(picked) = clicks.and_then(|c| c.picked_theme.as_ref()) {
            (Some(picked), "picker")
        } else if let Some(layout_theme) = layout.theme.as_ref() {
            (Some(layout_theme), "layout")
        } else if let Some(settings_theme) = self.settings.theme.as_ref() {
            (Some(settings_theme), "settings")
        } else {
            (None, "fallback")
        };

        let chosen_name = spec
            .map(|s| s.pick_for_appearance(is_dark))
            .unwrap_or(if is_dark { "night" } else { "light" });

        let fallback_name = if is_dark { "night" } else { "light" };
        let (final_name, theme_file) = self
            .themes
            .get(chosen_name)
            .map(|tf| (chosen_name, tf))
            .or_else(|| self.themes.get(fallback_name).map(|tf| (fallback_name, tf)))
            .expect("内置兜底主题 light/night 必须存在");

        theme_file.derive(final_name, source, &[&self.settings.colors, &layout.colors])
    }

    pub fn available_themes_for_active_layout(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .themes
            .keys()
            .filter(|t| {
                !self.layouts.contains_key(t.as_str()) || t.as_str() == self.active_layout_name
            })
            .cloned()
            .collect();
        names.sort();
        names
    }

    pub fn snapshot(&self) -> ShellStateSnapshot {
        self.compute_view().state_snapshot
    }

    pub fn update_setting(&mut self, key: &str, value: Value) -> Result<Value> {
        match key {
            "appearance" => {
                self.settings.appearance = serde_json::from_value(value)?;
            }
            "font" => {
                self.settings.font = value.as_str().context("font 必须为字符串")?.to_string();
            }
            "font_size" => {
                let sz = value.as_f64().context("font_size 必须为数字")? as f32;
                if !sz.is_finite() {
                    bail!("font_size 必须为有限数字");
                }
                self.settings.font_size = sz.clamp(10.0, 28.0);
            }
            "line_height" => {
                let lh = value.as_f64().context("line_height 必须为数字")? as f32;
                if !lh.is_finite() || !(0.8..=2.0).contains(&lh) {
                    bail!("line_height 超出有效范围 (0.8..=2.0): {lh}");
                }
                self.settings.line_height = lh;
            }
            "copy_on_select" => {
                self.settings.copy_on_select =
                    value.as_bool().context("copy_on_select 必须为布尔值")?;
            }
            "orchestration" => {
                let obj = value
                    .as_object()
                    .context("orchestration 必须为 JSON 对象")?;
                let mut normalized = serde_json::Map::new();
                if let Some(bot_val) = obj.get("defaultTaskBot") {
                    let tag = bot_val
                        .as_str()
                        .context("orchestration.defaultTaskBot 必须为字符串")?
                        .trim()
                        .trim_start_matches('@')
                        .to_ascii_lowercase();
                    if tag != "coordinator" && tag != "lonewolf" {
                        bail!(
                            "orchestration.defaultTaskBot 仅支持 coordinator 或 lonewolf，收到: {tag}"
                        );
                    }
                    normalized.insert("defaultTaskBot".to_string(), json!(tag));
                }
                if let Some(lw_val) = obj.get("loneWolf") {
                    let pol: ewe_core::agent::LoneWolfPolicy =
                        serde_json::from_value(lw_val.clone())
                            .context("orchestration.loneWolf 格式无效")?;
                    normalized.insert("loneWolf".to_string(), json!(pol.sanitized()));
                }
                self.settings
                    .extra
                    .insert("orchestration".to_string(), Value::Object(normalized));
            }
            other => bail!("不支持的 settings.json 字段: {other}"),
        }
        self.persist_settings()?;
        self.sync_live_snapshot();
        Ok(json!(self.settings))
    }

    pub fn sync_live_snapshot(&mut self) {
        let view = self.compute_view();
        let layout_val = json!(view.effective_layout);
        let opts_val = json!(view.layout_options);
        let theme_val = json!(view.theme);
        let settings_val = json!(self.settings);
        let keys_val = json!(self.keys);
        let focused_val = json!(self.focused_pane_id);
        let frame_val = json!({
            "available": self.frame_screens,
            "active": self.active_frame_screen,
            "params": self.active_frame_params,
        });
        let mode_val = json!({ "mode": self.workspace.mode() });
        let panels_val = json!(view.workspace_panels);
        let chrome_val = json!(view.chrome);
        let mut snap = self.snapshots.lock().unwrap();
        snap.publish(topics::LAYOUT, layout_val);
        snap.publish(topics::LAYOUT_OPTIONS, opts_val);
        snap.publish(topics::THEME, theme_val);
        snap.publish(topics::SETTINGS, settings_val);
        snap.publish(topics::KEYS, keys_val);
        snap.publish(topics::FOCUSED, focused_val);
        snap.publish(topics::FRAME, frame_val);
        snap.publish(topics::WORKSPACE_MODE, mode_val);
        snap.publish(topics::WORKSPACE_PANELS, panels_val);
        snap.publish(topics::WINDOW_CHROME, chrome_val);
    }

    pub fn dispatch_command(&mut self, cmd: CommandInvocation) -> Result<Value> {
        let result = self.dispatch_command_inner(cmd);
        if result.is_ok() {
            self.sync_live_snapshot();
        }
        result
    }

    fn dispatch_command_inner(&mut self, cmd: CommandInvocation) -> Result<Value> {
        match cmd.name.as_str() {
            "frame.open" | "overlay.open" => {
                let screen = cmd.args["screen"]
                    .as_str()
                    .or_else(|| cmd.args["mod"].as_str())
                    .context("缺少 args.screen")?;
                if !self.frame_screens.iter().any(|s| s == screen) {
                    bail!("未知 frame screen: {screen}");
                }
                self.active_frame_screen = Some(screen.to_string());
                self.active_frame_params = cmd.args.get("params").cloned().or_else(|| {
                    cmd.args
                        .get("tab")
                        .and_then(Value::as_str)
                        .map(|tab| json!({ "tab": tab }))
                });
                Ok(json!(self.snapshot()))
            }
            "frame.close" | "overlay.close" => {
                self.active_frame_screen = None;
                self.active_frame_params = None;
                Ok(json!(self.snapshot()))
            }
            "pane.focus" => {
                let id = cmd.args["id"].as_str().context("缺少 args.id")?;
                self.focused_pane_id = Some(id.to_string());
                Ok(json!({ "focused": id }))
            }
            "settings.set" => {
                let key = cmd.args["key"].as_str().context("缺少 args.key")?;
                let value = cmd.args.get("value").cloned().context("缺少 args.value")?;
                self.update_setting(key, value)
            }
            "layout.switch" => {
                let name = cmd.args["name"].as_str().context("缺少 args.name")?;
                if !self.layouts.contains_key(name) {
                    bail!("未知布局: {name}");
                }
                self.active_layout_name = name.to_string();
                self.last_error = None;
                Ok(json!(self.snapshot()))
            }
            "layout.toggle_between" => {
                let layouts: Vec<&str> = cmd
                    .args
                    .get("layouts")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();
                if layouts.len() < 2 {
                    bail!("args.layouts 至少需要两个布局名称");
                }
                let target = if let Some(idx) = layouts
                    .iter()
                    .position(|name| *name == self.active_layout_name)
                {
                    layouts[(idx + 1) % layouts.len()]
                } else {
                    layouts[0]
                };
                if !self.layouts.contains_key(target) {
                    bail!("未知布局: {target}");
                }
                self.active_layout_name = target.to_string();
                self.last_error = None;
                Ok(json!(self.snapshot()))
            }
            "layout.toggle" => {
                let id = cmd.args["id"].as_str().context("缺少 args.id")?.to_string();
                let authored_hidden = self
                    .active_layout()
                    .find_node_hidden(&id)
                    .with_context(|| format!("未找到节点 id: {id}"))?;
                let effective_hidden = self
                    .effective_layout()
                    .find_node_hidden(&id)
                    .unwrap_or(authored_hidden);
                let layout_name = self.active_layout_name.clone();
                let clicks = self.click_states.entry(layout_name.clone()).or_default();
                clicks.authored_hidden.insert(id.clone(), authored_hidden);
                clicks.hidden.insert(id, !effective_hidden);
                self.persist_click_state(&layout_name)?;
                Ok(json!({ "hidden": !effective_hidden }))
            }
            "layout.resize" => {
                let id = cmd.args["id"].as_str().context("缺少 args.id")?.to_string();
                let px = cmd.args["px"].as_f64().context("缺少 args.px")? as f32;
                if !px.is_finite() {
                    bail!("args.px 必须为有限数字");
                }
                self.active_layout()
                    .find_node_hidden(&id)
                    .with_context(|| format!("未找到节点 id: {id}"))?;
                let authored_size = self.active_layout().find_node_size_px(&id);
                let layout_name = self.active_layout_name.clone();
                let clicks = self.click_states.entry(layout_name.clone()).or_default();
                clicks.authored_sizes.insert(id.clone(), authored_size);
                clicks.sizes.insert(id, px.max(80.0));
                self.persist_click_state(&layout_name)?;
                Ok(json!({ "px": px.max(80.0) }))
            }
            "stack.select" => {
                let stack_id = cmd.args["stackId"]
                    .as_str()
                    .context("缺少 args.stackId")?
                    .to_string();
                let block_id = cmd.args["blockId"]
                    .as_str()
                    .context("缺少 args.blockId")?
                    .to_string();
                let authored_active = self
                    .active_layout()
                    .find_stack_active(&stack_id)
                    .with_context(|| format!("未找到 stack id: {stack_id}"))?;
                let layout_name = self.active_layout_name.clone();
                let clicks = self.click_states.entry(layout_name.clone()).or_default();
                clicks
                    .authored_stacks
                    .insert(stack_id.clone(), authored_active);
                clicks.active_stacks.insert(stack_id.clone(), block_id.clone());
                self.persist_click_state(&layout_name)?;
                if stack_id == PRIMARY_STACK_ID {
                    self.workspace.on_surface_changed(&block_id);
                }
                Ok(json!({ "active": block_id }))
            }
            "workspace.mode.set" => {
                let mode = cmd.args["mode"].as_str().context("缺少 args.mode")?;
                let updated = self.workspace.set_mode(mode)?;
                Ok(json!({ "mode": updated }))
            }
            "workspace.mode.toggle" => {
                let updated = self.workspace.toggle_mode()?;
                Ok(json!({ "mode": updated }))
            }
            "workspace.details.set" => {
                let open = cmd.args["open"].as_bool().context("缺少 args.open")?;
                self.workspace.set_details_open(open);
                let chrome = self.chrome_view_model();
                Ok(json!({ "open": chrome.details_open, "chrome": chrome }))
            }
            "workspace.details.toggle" => {
                let currently_open = self.chrome_view_model().details_open;
                self.workspace.toggle_details(currently_open);
                let chrome = self.chrome_view_model();
                Ok(json!({ "open": chrome.details_open, "chrome": chrome }))
            }
            "workspace.panel.open" => {
                let slot = cmd.args["slot"]
                    .as_str()
                    .unwrap_or(DEFAULT_SIDE_SLOT_ID);
                let panel_id = cmd.args["panelId"].as_str();
                let payload = cmd.args.get("payload").cloned().filter(|v| !v.is_null());
                let expanded = cmd.args.get("expanded").and_then(Value::as_bool);
                let authored = self.active_layout().clone();
                self.workspace
                    .open_panel(&authored, slot, panel_id, payload, expanded);
                Ok(json!(self.workspace_panels_snapshot(Some(slot))))
            }
            "workspace.panel.close" => {
                let slot = cmd.args["slot"]
                    .as_str()
                    .unwrap_or(DEFAULT_SIDE_SLOT_ID);
                let panel_id = cmd.args["panelId"].as_str();
                self.workspace.close_panel(slot, panel_id);
                Ok(json!(self.workspace_panels_snapshot(Some(slot))))
            }
            "workspace.panel.toggle" => {
                let slot = cmd.args["slot"]
                    .as_str()
                    .unwrap_or(DEFAULT_SIDE_SLOT_ID);
                let currently_open = self.chrome_view_model().side_open;
                let authored = self.active_layout().clone();
                self.workspace.toggle_side(&authored, slot, currently_open);
                Ok(json!(self.workspace_panels_snapshot(Some(slot))))
            }
            "workspace.panel.expand" => {
                let slot = cmd.args["slot"]
                    .as_str()
                    .unwrap_or(DEFAULT_SIDE_SLOT_ID);
                let expanded = cmd.args["expanded"]
                    .as_bool()
                    .context("缺少 args.expanded")?;
                let active_surface = self.active_primary_surface();
                let authored = self.active_layout().clone();
                self.workspace
                    .set_expanded(&authored, slot, expanded, &active_surface);
                Ok(json!(self.workspace_panels_snapshot(Some(slot))))
            }
            "workspace.panel.expand.toggle" => {
                let slot = cmd.args["slot"]
                    .as_str()
                    .unwrap_or(DEFAULT_SIDE_SLOT_ID);
                let currently_expanded = self.chrome_view_model().expanded;
                let active_surface = self.active_primary_surface();
                let authored = self.active_layout().clone();
                self.workspace
                    .set_expanded(&authored, slot, !currently_expanded, &active_surface);
                Ok(json!(self.workspace_panels_snapshot(Some(slot))))
            }
            "workspace.history.go" => {
                let delta = cmd.args["delta"].as_i64().context("缺少 args.delta")? as i32;
                let entry = self.navigate_history(delta);
                Ok(json!({ "entry": entry, "chrome": self.chrome_view_model() }))
            }
            "floating.move" => {
                let id = cmd.args["id"].as_str().context("缺少 args.id")?.to_string();
                let edge = cmd.args["edge"]
                    .as_str()
                    .context("缺少 args.edge")?
                    .to_string();
                let align = cmd.args["align"].as_str().unwrap_or("end").to_string();
                let layout_name = self.active_layout_name.clone();
                let clicks = self.click_states.entry(layout_name.clone()).or_default();
                clicks
                    .floating_edges
                    .insert(id, (edge.clone(), align.clone()));
                self.persist_click_state(&layout_name)?;
                Ok(json!({ "edge": edge, "align": align }))
            }
            "layout.option.set" => {
                let key = cmd.args["key"]
                    .as_str()
                    .context("缺少 args.key")?
                    .to_string();
                let value = cmd.args.get("value").cloned().context("缺少 args.value")?;
                let layout_name = self.active_layout_name.clone();
                if !self.active_layout().options.contains_key(&key) {
                    bail!("当前布局 `{layout_name}` 未声明选项 `{key}`");
                }
                self.settings
                    .layouts
                    .entry(layout_name)
                    .or_default()
                    .insert(key, value);
                self.persist_settings()?;
                Ok(json!(self.snapshot()))
            }
            "layout.state.reset" => {
                let layout_name = self.active_layout_name.clone();
                self.click_states.remove(&layout_name);
                let state_path = self.click_state_path(&layout_name);
                if state_path.exists() {
                    let _ = fs::remove_file(state_path);
                }
                Ok(json!(self.snapshot()))
            }
            "theme.pick" => {
                let name = cmd.args["name"]
                    .as_str()
                    .context("缺少 args.name")?
                    .to_string();
                if !self.themes.contains_key(&name) {
                    bail!("未知主题: {name}");
                }
                let target_is_dark = self.themes[&name].is_dark();
                let layout_name = self.active_layout_name.clone();
                let clicks = self.click_states.entry(layout_name.clone()).or_default();
                let base_spec = clicks
                    .picked_theme
                    .clone()
                    .or_else(|| self.layouts[&layout_name].theme.clone())
                    .or_else(|| self.settings.theme.clone())
                    .unwrap_or(ThemeSpec::Adaptive {
                        light: "light".into(),
                        dark: "night".into(),
                    });
                clicks.picked_theme = Some(base_spec.with_picked_side(name, target_is_dark));
                self.settings.appearance = if target_is_dark {
                    Appearance::Dark
                } else {
                    Appearance::Light
                };
                self.persist_click_state(&layout_name)?;
                self.persist_settings()?;
                Ok(json!(self.resolve_theme()))
            }
            "theme.toggle" => {
                let next_dark = !self.effective_is_dark();
                self.settings.appearance = if next_dark {
                    Appearance::Dark
                } else {
                    Appearance::Light
                };
                let layout_name = self.active_layout_name.clone();
                if let Some(clicks) = self.click_states.get_mut(&layout_name) {
                    if matches!(clicks.picked_theme, Some(ThemeSpec::Single(_))) {
                        clicks.picked_theme = None;
                        let _ = self.persist_click_state(&layout_name);
                    }
                }
                self.persist_settings()?;
                Ok(json!(self.resolve_theme()))
            }
            other => bail!("未知宿主命令: {other}"),
        }
    }

    fn click_state_path(&self, layout_name: &str) -> PathBuf {
        self.state_dir
            .join("layouts")
            .join(format!("{layout_name}.json"))
    }

    fn persist_click_state(&self, layout_name: &str) -> Result<()> {
        let dir = self.state_dir.join("layouts");
        fs::create_dir_all(&dir)?;
        if let Some(st) = self.click_states.get(layout_name) {
            let body = serde_json::to_vec_pretty(st)?;
            write_atomic(&self.click_state_path(layout_name), &body)?;
        }
        Ok(())
    }

    pub fn set_settings_lock(&mut self, lock: SettingsFileLock) {
        self.settings_lock = lock;
    }

    fn persist_settings(&self) -> Result<()> {
        if self.read_only_config {
            return Ok(());
        }
        let path = self.config_dir.join("settings.json");
        let serialized = serde_json::to_value(&self.settings)?;
        patch_settings_json_atomic(&path, &self.settings_lock, |root| {
            if let Value::Object(map) = serialized {
                // 仅覆盖 ShellEngine 管理的字段，完整保留磁盘上可能刚被 ModelFamilyStore 写入的 `modelFamilies`/`projects`
                for key in [
                    "theme",
                    "appearance",
                    "colors",
                    "font",
                    "font_size",
                    "line_height",
                    "ui_font",
                    "copy_on_select",
                    "default_layout",
                    "layouts",
                ] {
                    if let Some(val) = map.get(key) {
                        root.insert(key.to_string(), val.clone());
                    } else {
                        root.remove(key);
                    }
                }
            }
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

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
    fn resolves_claude_light_and_night_and_persists_state_to_xdg_state_dir() {
        let config_dir = temp_dir("ewe-engine-cfg");
        let state_dir = temp_dir("ewe-engine-state");
        let frame_dir = temp_dir("ewe-engine-frame");

        // 从仓库 defaults 种子初始化 config_dir
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("defaults");
        crate::paths::seed_config_from_defaults(&defaults_dir, &config_dir).unwrap();

        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let mut engine = ShellEngine::load_from_paths(
            &config_dir,
            &state_dir,
            &defaults_dir.join("frame"),
            snapshots,
        )
        .unwrap();

        assert!(engine.frame_screens.contains(&"search".to_string()));
        engine
            .dispatch_command(CommandInvocation {
                name: "frame.open".into(),
                args: json!({ "screen": "search" }),
            })
            .unwrap();
        assert_eq!(
            engine.snapshot().active_frame_screen.as_deref(),
            Some("search")
        );
        engine
            .dispatch_command(CommandInvocation {
                name: "frame.close".into(),
                args: json!({}),
            })
            .unwrap();
        assert_eq!(engine.snapshot().active_frame_screen, None);

        assert_eq!(
            engine.available_themes_for_active_layout(),
            vec!["light".to_string(), "night".to_string()]
        );
        let initial = engine.resolve_theme();
        assert_eq!(initial.name, "night");
        assert!(initial.is_dark);
        assert_eq!(initial.tokens.accent, "#d97757");
        assert!(!engine.snapshot().navigator_hidden);

        // 切换到 light 主题，交互状态应持久化到 state_dir/layouts/main.json，而非 config_dir
        engine
            .dispatch_command(CommandInvocation {
                name: "theme.pick".into(),
                args: json!({ "name": "light" }),
            })
            .unwrap();
        let picked = engine.resolve_theme();
        assert_eq!(picked.name, "light");
        assert!(!picked.is_dark);
        assert_eq!(picked.tokens.accent, "#c6613f");
        assert!(state_dir.join("layouts").join("main.json").is_file());
        assert!(!config_dir.join("layouts").join(".state").exists());

        // 折叠左栏与展开 workspace-side 应反映到 snapshot.navigator_hidden / side_open
        assert!(!engine.snapshot().side_open);
        engine
            .dispatch_command(CommandInvocation {
                name: "layout.toggle".into(),
                args: json!({ "id": "navigator" }),
            })
            .unwrap();
        assert!(engine.snapshot().navigator_hidden);
        engine
            .dispatch_command(CommandInvocation {
                name: "workspace.panel.open".into(),
                args: json!({ "slot": "workspace-side", "panelId": "toolbox" }),
            })
            .unwrap();
        assert!(engine.snapshot().side_open);

        let _ = fs::remove_dir_all(&config_dir);
        let _ = fs::remove_dir_all(&state_dir);
        let _ = fs::remove_dir_all(&frame_dir);
    }

    #[test]
    fn layout_resize_validates_clamps_and_persists_pane_sizes() {
        let base = std::env::temp_dir().join(format!(
            "ewe-shell-resize-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config_dir = base.join("config");
        let state_dir = base.join("state");
        let frame_dir = base.join("frame");
        let defaults = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        crate::paths::seed_config_from_defaults(&defaults, &config_dir).unwrap();

        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let mut engine =
            ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots).unwrap();
        assert_eq!(engine.effective_layout().find_node_size_px("navigator"), Some(264.0));
        assert_eq!(
            engine.effective_layout().find_node_size_px("workspace-side"),
            Some(400.0)
        );

        // 合法调整 navigator 与 workspace-side，小于 80px 时应钳位到 80px
        let r1 = engine
            .dispatch_command(CommandInvocation {
                name: "layout.resize".into(),
                args: json!({ "id": "navigator", "px": 320.0 }),
            })
            .unwrap();
        assert_eq!(r1["px"], json!(320.0));
        let r2 = engine
            .dispatch_command(CommandInvocation {
                name: "layout.resize".into(),
                args: json!({ "id": "workspace-side", "px": 40.0 }),
            })
            .unwrap();
        assert_eq!(r2["px"], json!(80.0));

        assert_eq!(engine.effective_layout().find_node_size_px("navigator"), Some(320.0));
        assert_eq!(
            engine.effective_layout().find_node_size_px("workspace-side"),
            Some(80.0)
        );

        // 未知节点必须拒绝，不污染状态
        assert!(
            engine
                .dispatch_command(CommandInvocation {
                    name: "layout.resize".into(),
                    args: json!({ "id": "non-existent", "px": 300.0 }),
                })
                .is_err()
        );

        // 重新加载后调整后的宽度应保持持久化
        let snapshots2 = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let reloaded =
            ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots2).unwrap();
        assert_eq!(
            reloaded.effective_layout().find_node_size_px("navigator"),
            Some(320.0)
        );
        assert_eq!(
            reloaded.effective_layout().find_node_size_px("workspace-side"),
            Some(80.0)
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unified_workspace_mode_panel_slot_breakpoints_and_history_work() {
        let base = std::env::temp_dir().join(format!(
            "ewe-shell-workspace-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config_dir = base.join("config");
        let state_dir = base.join("state");
        let frame_dir = base.join("frame");
        let defaults = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        crate::paths::seed_config_from_defaults(&defaults, &config_dir).unwrap();

        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let mut engine =
            ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots).unwrap();

        assert_eq!(engine.snapshot().active_layout, "main");
        assert_eq!(engine.snapshot().workspace_mode, "chat");
        assert!(!engine.snapshot().side_open);
        assert!(!engine.snapshot().details_open);

        // Chat <-> Code 模式切换不重建布局，且持久化至 workspace.json
        engine
            .dispatch_command(CommandInvocation {
                name: "workspace.mode.toggle".into(),
                args: json!({}),
            })
            .unwrap();
        assert_eq!(engine.snapshot().workspace_mode, "code");
        assert!(state_dir.join("workspace.json").is_file());

        // 切入 @ewe 对话类型时，应自动按 profiles["ewe"] 打开 activity
        engine.update_workspace_context(WorkspaceContextSnapshot {
            active_conversation_id: Some("conv-ewe".into()),
            session_scope: "ewe".into(),
            thread_type: "ewe".into(),
            active_title: "@ewe".into(),
            known_conversation_ids: vec!["conv-ewe".into(), "conv-chat".into()],
            viewport_width: 1440.0,
            ..WorkspaceContextSnapshot::default()
        });
        let chrome = engine.chrome_view_model();
        assert!(chrome.side_open);
        assert_eq!(chrome.active_panel_id.as_deref(), Some("activity"));
        assert!(chrome.merge_side_tabs_in_header);

        // 铺满 workspace-side 隐藏 workspace-primary 并清除内联 width
        engine
            .dispatch_command(CommandInvocation {
                name: "workspace.panel.expand".into(),
                args: json!({ "slot": "workspace-side", "expanded": true }),
            })
            .unwrap();
        assert!(engine.chrome_view_model().expanded);
        assert_eq!(
            engine.effective_layout().find_node_hidden("workspace-primary"),
            Some(true)
        );

        // 切换到非 Chat 主视图（pane-review）应自动收起右侧抽屉并退出铺满，且写入历史栈
        engine
            .dispatch_command(CommandInvocation {
                name: "stack.select".into(),
                args: json!({ "stackId": "workspace-primary", "blockId": "pane-review" }),
            })
            .unwrap();
        let review_chrome = engine.chrome_view_model();
        assert!(!review_chrome.side_open);
        assert!(!review_chrome.expanded);
        assert!(review_chrome.can_go_back);

        // 历史后退回到 pane-chat，自动恢复 @ewe 的 side_open 记忆
        let back = engine.navigate_history(-1).unwrap();
        assert_eq!(back.surface, "pane-chat");
        assert_eq!(back.conversation_id.as_deref(), Some("conv-ewe"));
        assert!(engine.chrome_view_model().side_open);

        // 宽屏 >= 1360 允许 Details 与 Side 共存，1200 断点下互斥
        engine
            .dispatch_command(CommandInvocation {
                name: "workspace.details.set".into(),
                args: json!({ "open": true }),
            })
            .unwrap();
        assert!(engine.chrome_view_model_for_viewport(Some(1440.0), None, None).details_open);
        assert!(engine.chrome_view_model_for_viewport(Some(1440.0), None, None).side_open);
        let mid = engine.chrome_view_model_for_viewport(Some(1200.0), None, None);
        assert!(mid.details_open);
        assert!(!mid.side_open);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn persist_settings_preserves_model_families_and_frame_open_forwards_tab() {
        let config_dir = temp_dir("ewe-engine-mf-cfg");
        let state_dir = temp_dir("ewe-engine-mf-state");
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("defaults");
        crate::paths::seed_config_from_defaults(&defaults_dir, &config_dir).unwrap();

        // 预先在 settings.json 中写入 modelFamilies 与 projects 字段
        let settings_path = config_dir.join("settings.json");
        let mut raw: serde_json::Map<String, Value> =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        raw.insert(
            "modelFamilies".into(),
            json!({ "fast": { "model": "/haiku/i", "effort": "low" } }),
        );
        raw.insert(
            "projects".into(),
            json!({ "/repo/ewe": { "modelFamilies": { "coding": { "effort": "max" } } } }),
        );
        fs::write(&settings_path, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();

        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let mut engine = ShellEngine::load_from_paths(
            &config_dir,
            &state_dir,
            &defaults_dir.join("frame"),
            snapshots,
        )
        .unwrap();

        // 修改字体大小并落盘：绝不能抹掉 modelFamilies 与 projects
        engine.update_setting("font_size", json!(16.0)).unwrap();
        let after: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(after["font_size"], 16.0);
        assert_eq!(after["modelFamilies"]["fast"]["model"], "/haiku/i");
        assert_eq!(
            after["projects"]["/repo/ewe"]["modelFamilies"]["coding"]["effort"],
            "max"
        );

        // frame.open 携带 tab 参数应同步写入 active_frame_params，frame.close 清空
        engine
            .dispatch_command(CommandInvocation {
                name: "frame.open".into(),
                args: json!({ "screen": "settings", "tab": "model-families" }),
            })
            .unwrap();
        assert_eq!(
            engine.snapshot().active_frame_screen.as_deref(),
            Some("settings")
        );
        assert_eq!(
            engine
                .snapshot()
                .active_frame_params
                .as_ref()
                .and_then(|v| v["tab"].as_str()),
            Some("model-families")
        );
        engine
            .dispatch_command(CommandInvocation {
                name: "frame.close".into(),
                args: json!({}),
            })
            .unwrap();
        assert!(engine.snapshot().active_frame_params.is_none());

        let _ = fs::remove_dir_all(&config_dir);
        let _ = fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn compute_view_matches_individual_accessors_and_sync_live_snapshot() {
        let base = std::env::temp_dir().join(format!(
            "ewe-shell-compute-view-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config_dir = base.join("config");
        let state_dir = base.join("state");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../defaults/layouts/main.json"),
        )
        .unwrap();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let mut engine =
            ShellEngine::load_from_paths(&config_dir, &state_dir, &config_dir.join("frame"), snapshots.clone())
                .unwrap();

        let view = engine.compute_view();
        assert_eq!(json!(view.theme), json!(engine.resolve_theme()));
        assert_eq!(json!(view.effective_layout), json!(engine.effective_layout()));
        assert_eq!(json!(view.chrome), json!(engine.chrome_view_model()));
        assert_eq!(
            json!(view.workspace_panels),
            json!(engine.workspace_panels_snapshot(None))
        );
        assert_eq!(json!(view.state_snapshot), json!(engine.snapshot()));

        // sync_live_snapshot 写入的结果应与 compute_view 一致
        engine.sync_live_snapshot();
        let snap = snapshots.lock().unwrap();
        assert_eq!(snap.get(topics::LAYOUT).unwrap(), json!(view.effective_layout));
        assert_eq!(snap.get(topics::THEME).unwrap(), json!(view.theme));
        assert_eq!(snap.get(topics::WINDOW_CHROME).unwrap(), json!(view.chrome));
        assert_eq!(
            snap.get(topics::WORKSPACE_PANELS).unwrap(),
            json!(view.workspace_panels)
        );
        drop(snap);

        // 视口宽度覆盖也应一致
        let narrow = engine.compute_view_for_viewport(Some(640.0));
        assert_eq!(
            json!(narrow.effective_layout),
            json!(engine.effective_layout_for_viewport(Some(640.0)))
        );
        assert_eq!(
            json!(narrow.chrome),
            json!(engine.chrome_view_model_for_viewport(Some(640.0), None, None))
        );

        let _ = fs::remove_dir_all(&base);
    }
}
