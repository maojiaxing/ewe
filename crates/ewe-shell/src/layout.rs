//! 仿 herdr-app 的声明式 Layout 节点树、Pane Frame 外框定义、交互点击状态（`.state/`）与选项补丁（`options/set`）。

use crate::theme::ThemeSpec;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutDocument {
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub theme: Option<ThemeSpec>,
    #[serde(default)]
    pub colors: HashMap<String, String>,
    #[serde(default)]
    pub options: HashMap<String, LayoutOptionDef>,
    #[serde(default)]
    pub floating: Vec<FloatingBlock>,
    pub root: LayoutNode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum LayoutOptionDef {
    Switch {
        label: String,
        #[serde(default)]
        default: bool,
        #[serde(default)]
        set: HashMap<String, NodePatch>,
    },
    Choice {
        label: String,
        values: Vec<String>,
        default: String,
        #[serde(default)]
        set: HashMap<String, HashMap<String, NodePatch>>,
    },
}

// 绕开 serde internally-tagged enum + serde_json/arbitrary_precision 反序列化浮点数的已知限制。
fn de_f32<'de, D>(deserializer: D) -> std::result::Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    val.as_f64()
        .map(|n| n as f32)
        .ok_or_else(|| serde::de::Error::custom("expected number"))
}

fn de_opt_f32<'de, D>(deserializer: D) -> std::result::Result<Option<f32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    if val.is_null() {
        return Ok(None);
    }
    val.as_f64()
        .map(|n| Some(n as f32))
        .ok_or_else(|| serde::de::Error::custom("expected number or null"))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodePatch {
    #[serde(default)]
    pub hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<NodeSize>,
    #[serde(default, deserialize_with = "de_opt_f32")]
    pub gap: Option<f32>,
    #[serde(default, deserialize_with = "de_opt_f32")]
    pub padding: Option<f32>,
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub pane: Option<PaneFramePatch>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PaneFramePatch {
    #[serde(default, deserialize_with = "de_opt_f32")]
    pub gap: Option<f32>,
    #[serde(default, deserialize_with = "de_opt_f32")]
    pub radius: Option<f32>,
    #[serde(default, deserialize_with = "de_opt_f32")]
    pub veil: Option<f32>,
}

/// 对应 herdr-app `tab` block 或分屏容器中的 Pane Frame 外框定义
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneFrame {
    #[serde(default = "default_pane_gap", deserialize_with = "de_f32")]
    pub gap: f32,
    #[serde(default = "default_pane_radius", deserialize_with = "de_f32")]
    pub radius: f32,
    #[serde(default = "default_pane_bg")]
    pub background: String,
    #[serde(default)]
    pub border: Option<BorderSpec>,
    #[serde(default)]
    pub focus: Option<BorderSpec>,
    /// 非焦点分屏淡化遮罩强度（0.0 = 关闭，推荐 0.15~0.35）
    #[serde(default, deserialize_with = "de_f32")]
    pub veil: f32,
    /// 单分屏时是否仍绘制外框与标题栏
    #[serde(default)]
    pub lone: bool,
    #[serde(default)]
    pub header: Option<PaneHeaderSpec>,
}

impl Default for PaneFrame {
    fn default() -> Self {
        Self {
            gap: default_pane_gap(),
            radius: default_pane_radius(),
            background: default_pane_bg(),
            border: Some(BorderSpec {
                width: 1.0,
                color: "border".into(),
            }),
            focus: Some(BorderSpec {
                width: 1.5,
                color: "accent".into(),
            }),
            veil: 0.0,
            lone: false,
            header: None,
        }
    }
}

fn default_pane_gap() -> f32 {
    6.0
}
fn default_pane_radius() -> f32 {
    6.0
}
fn default_pane_bg() -> String {
    "surface".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BorderSpec {
    #[serde(deserialize_with = "de_f32")]
    pub width: f32,
    pub color: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneHeaderSpec {
    #[serde(rename = "mod", alias = "extension")]
    pub mod_name: String,
    #[serde(default = "default_header_height", deserialize_with = "de_f32")]
    pub height: f32,
    #[serde(default = "default_header_pos")]
    pub position: String, // "top" | "bottom"
    #[serde(default = "default_header_reveal")]
    pub reveal: String, // "always" | "hover"
}

fn default_header_height() -> f32 {
    28.0
}
fn default_header_pos() -> String {
    "top".to_string()
}
fn default_header_reveal() -> String {
    "always".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(untagged)]
pub enum NodeSize {
    PxObj { px: f32 },
    WeightObj { weight: f32 },
    PxNumber(f32),
}

// 绕开 serde internally-tagged enum + untagged enum 在启用 serde_json/arbitrary_precision 时的反序列化缺陷。
impl<'de> Deserialize<'de> for NodeSize {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let val = serde_json::Value::deserialize(deserializer)?;
        if let Some(n) = val.as_f64() {
            return Ok(NodeSize::PxNumber(n as f32));
        }
        if let Some(obj) = val.as_object()
            && obj.len() == 1
        {
            if let Some(n) = obj.get("px").and_then(serde_json::Value::as_f64) {
                return Ok(NodeSize::PxObj { px: n as f32 });
            }
            if let Some(n) = obj.get("weight").and_then(serde_json::Value::as_f64) {
                return Ok(NodeSize::WeightObj { weight: n as f32 });
            }
        }
        Err(serde::de::Error::custom(
            "expected NodeSize number, {\"px\": n}, or {\"weight\": n}",
        ))
    }
}

impl NodeSize {
    pub fn as_px(&self) -> Option<f32> {
        match self {
            NodeSize::PxObj { px } | NodeSize::PxNumber(px) => Some(*px),
            NodeSize::WeightObj { .. } => None,
        }
    }

    pub fn as_weight(&self) -> Option<f32> {
        match self {
            NodeSize::WeightObj { weight } => Some(*weight),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FloatingBlock {
    pub id: String,
    pub edge: String,
    pub align: String,
    #[serde(default)]
    pub peek: Option<f32>,
    pub content: BlockContent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelSlotPanelRef {
    #[serde(rename = "mod", alias = "extension")]
    pub mod_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub props: serde_json::Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelSlotProfile {
    #[serde(default)]
    pub default_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_panel: Option<String>,
    #[serde(default)]
    pub panels: Vec<PanelSlotPanelRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum LayoutNode {
    Row {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<NodeSize>,
        #[serde(default, deserialize_with = "de_opt_f32")]
        flex: Option<f32>,
        #[serde(default, deserialize_with = "de_opt_f32")]
        gap: Option<f32>,
        #[serde(default, deserialize_with = "de_opt_f32")]
        padding: Option<f32>,
        #[serde(default)]
        background: Option<String>,
        /// 当该容器直接承载多块分屏时，可统一声明 PaneFrame 外框样式
        #[serde(default)]
        pane: Option<PaneFrame>,
        #[serde(default = "default_true")]
        resizable: bool,
        #[serde(default)]
        hidden: bool,
        children: Vec<LayoutNode>,
    },
    Column {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<NodeSize>,
        #[serde(default, deserialize_with = "de_opt_f32")]
        flex: Option<f32>,
        #[serde(default, deserialize_with = "de_opt_f32")]
        gap: Option<f32>,
        #[serde(default, deserialize_with = "de_opt_f32")]
        padding: Option<f32>,
        #[serde(default)]
        background: Option<String>,
        #[serde(default)]
        pane: Option<PaneFrame>,
        #[serde(default = "default_true")]
        resizable: bool,
        #[serde(default)]
        hidden: bool,
        children: Vec<LayoutNode>,
    },
    Stack {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<NodeSize>,
        #[serde(default, deserialize_with = "de_opt_f32")]
        flex: Option<f32>,
        #[serde(default)]
        background: Option<String>,
        #[serde(default)]
        hidden: bool,
        active: String,
        children: Vec<LayoutNode>,
    },
    Block {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<NodeSize>,
        #[serde(default, deserialize_with = "de_opt_f32")]
        flex: Option<f32>,
        #[serde(default, deserialize_with = "de_opt_f32")]
        padding: Option<f32>,
        #[serde(default)]
        background: Option<String>,
        #[serde(default)]
        hidden: bool,
        content: BlockContent,
    },
    #[serde(rename = "panel_slot")]
    PanelSlot {
        id: String,
        slot: String,
        #[serde(
            default,
            rename = "expandTarget",
            skip_serializing_if = "Option::is_none"
        )]
        expand_target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<NodeSize>,
        #[serde(default, deserialize_with = "de_opt_f32")]
        flex: Option<f32>,
        #[serde(default)]
        background: Option<String>,
        #[serde(default)]
        hidden: bool,
        #[serde(default)]
        profiles: HashMap<String, PanelSlotProfile>,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum BlockContent {
    Mod {
        #[serde(rename = "mod")]
        mod_name: String,
        props: serde_json::Value,
    },
    Tab {
        tab: String, // e.g. "active"
        pane: PaneFrame,
    },
}

impl<'de> Deserialize<'de> for BlockContent {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        // 在区分 Mod / Tab 之前解析别名，避免 untagged 回退到 Tab 吞掉重复字段错误。
        #[derive(Deserialize)]
        struct Fields {
            #[serde(rename = "mod", alias = "extension")]
            mod_name: Option<String>,
            #[serde(default)]
            props: serde_json::Value,
            #[serde(flatten)]
            rest: serde_json::Value,
        }
        #[derive(Deserialize)]
        struct Tab {
            tab: String,
            #[serde(default)]
            pane: PaneFrame,
        }

        let fields = Fields::deserialize(deserializer)?;
        if let Some(mod_name) = fields.mod_name {
            let mod_name = mod_name
                .strip_prefix("frame/")
                .unwrap_or(&mod_name)
                .to_string();
            return Ok(Self::Mod {
                mod_name,
                props: fields.props,
            });
        }
        let Tab { tab, pane } = Tab::deserialize(fields.rest).map_err(serde::de::Error::custom)?;
        Ok(Self::Tab { tab, pane })
    }
}

impl BlockContent {
    pub fn mod_name(&self) -> Option<&str> {
        match self {
            BlockContent::Mod { mod_name, .. } => Some(mod_name.as_str()),
            BlockContent::Tab { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LayoutClickState {
    #[serde(default)]
    pub hidden: HashMap<String, bool>,
    #[serde(default)]
    pub sizes: HashMap<String, f32>,
    #[serde(default)]
    pub active_stacks: HashMap<String, String>,
    #[serde(default)]
    pub floating_edges: HashMap<String, (String, String)>,
    #[serde(default)]
    pub picked_theme: Option<ThemeSpec>,
    #[serde(default)]
    pub authored_hidden: HashMap<String, bool>,
    #[serde(default)]
    pub authored_sizes: HashMap<String, Option<f32>>,
    #[serde(default)]
    pub authored_stacks: HashMap<String, String>,
}

impl LayoutClickState {
    pub fn is_empty(&self) -> bool {
        self.hidden.is_empty()
            && self.sizes.is_empty()
            && self.active_stacks.is_empty()
            && self.floating_edges.is_empty()
            && self.picked_theme.is_none()
    }

    pub fn reconcile_with_authored(&mut self, doc: &LayoutDocument) {
        self.hidden.retain(|id, _| {
            let current = doc.find_node_hidden(id);
            match (current, self.authored_hidden.get(id)) {
                (Some(cur), Some(prev)) => cur == *prev,
                _ => false,
            }
        });
        self.authored_hidden
            .retain(|id, _| self.hidden.contains_key(id));
        self.sizes.retain(|id, _| {
            let current = doc.find_node_size_px(id);
            match self.authored_sizes.get(id) {
                Some(prev) => current == *prev,
                None => false,
            }
        });
        self.authored_sizes
            .retain(|id, _| self.sizes.contains_key(id));
        self.active_stacks.retain(|id, _| {
            let current = doc.find_stack_active(id);
            match (current, self.authored_stacks.get(id)) {
                (Some(cur), Some(prev)) => cur == *prev,
                _ => false,
            }
        });
        self.authored_stacks
            .retain(|id, _| self.active_stacks.contains_key(id));
        self.floating_edges
            .retain(|id, _| doc.floating.iter().any(|fl| fl.id == *id));
    }
}

impl LayoutDocument {
    /// 仅新工作台显式使用；普通 Serialize 仍向旧工作台输出 `mod`。
    pub fn to_extension_json(&self) -> serde_json::Result<serde_json::Value> {
        use serde_json::Value;

        fn rename(reference: &mut Value) {
            if let Some(object) = reference.as_object_mut()
                && let Some(name) = object.remove("mod")
            {
                object.insert("extension".into(), name);
            }
        }

        // 只沿布局结构遍历，props、颜色等用户数据中也可能有名为 mod 的键。
        fn visit(node: &mut Value) {
            for path in ["/content", "/pane/header", "/content/pane/header"] {
                if let Some(reference) = node.pointer_mut(path) {
                    rename(reference);
                }
            }
            if let Some(profiles) = node.get_mut("profiles").and_then(Value::as_object_mut) {
                for profile in profiles.values_mut() {
                    if let Some(panels) = profile["panels"].as_array_mut() {
                        panels.iter_mut().for_each(rename);
                    }
                }
            }
            if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
                children.iter_mut().for_each(visit);
            }
        }

        let mut doc = serde_json::to_value(self)?;
        visit(&mut doc["root"]);
        if let Some(floating) = doc["floating"].as_array_mut() {
            floating.iter_mut().for_each(visit);
        }
        Ok(doc)
    }

    pub fn validate(&self) -> Result<()> {
        let name = self.name.trim();
        if name.is_empty()
            || name != self.name
            || name.len() > 64
            || name.starts_with('.')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            bail!("layout.name 必须为单个安全文件名（仅允许字母、数字、-、_）");
        }
        let mut seen = HashSet::new();
        validate_node(&self.root, &mut seen)?;
        for fl in &self.floating {
            if fl.id.trim().is_empty() {
                bail!("floating 节点缺少非空 id");
            }
            if !seen.insert(fl.id.clone()) {
                bail!("布局树存在重复节点 id: {}", fl.id);
            }
            if fl.content.mod_name().unwrap_or("").trim().is_empty() {
                bail!("floating `{}` 缺少 content.mod 或 content.extension", fl.id);
            }
        }
        Ok(())
    }

    pub fn resolve_effective(
        &self,
        clicks: &LayoutClickState,
        option_values: &HashMap<String, serde_json::Value>,
    ) -> LayoutDocument {
        let mut resolved = self.clone();

        apply_clicks_recursive(&mut resolved.root, clicks);
        for fl in &mut resolved.floating {
            if let Some((edge, align)) = clicks.floating_edges.get(&fl.id) {
                fl.edge = edge.clone();
                fl.align = align.clone();
            }
        }

        for (opt_key, def) in &self.options {
            let chosen = option_values.get(opt_key);
            match def {
                LayoutOptionDef::Switch { default, set, .. } => {
                    let enabled = chosen.and_then(|v| v.as_bool()).unwrap_or(*default);
                    if enabled {
                        for (node_id, patch) in set {
                            apply_patch_recursive(&mut resolved.root, node_id, patch);
                        }
                    }
                }
                LayoutOptionDef::Choice { default, set, .. } => {
                    let val = chosen.and_then(|v| v.as_str()).unwrap_or(default.as_str());
                    if let Some(patches) = set.get(val) {
                        for (node_id, patch) in patches {
                            apply_patch_recursive(&mut resolved.root, node_id, patch);
                        }
                    }
                }
            }
        }

        resolved
    }

    pub fn effective_option_values(
        &self,
        saved: Option<&HashMap<String, serde_json::Value>>,
    ) -> HashMap<String, serde_json::Value> {
        let mut out = HashMap::new();
        for (key, def) in &self.options {
            if let Some(v) = saved.and_then(|m| m.get(key)) {
                out.insert(key.clone(), v.clone());
            } else {
                let def_val = match def {
                    LayoutOptionDef::Switch { default, .. } => serde_json::Value::Bool(*default),
                    LayoutOptionDef::Choice { default, .. } => {
                        serde_json::Value::String(default.clone())
                    }
                };
                out.insert(key.clone(), def_val);
            }
        }
        out
    }

    pub fn find_node_hidden(&self, target_id: &str) -> Option<bool> {
        find_hidden_recursive(&self.root, target_id)
    }

    pub fn find_node_size_px(&self, target_id: &str) -> Option<f32> {
        find_size_recursive(&self.root, target_id)
    }

    pub fn find_stack_active(&self, stack_id: &str) -> Option<String> {
        find_stack_recursive(&self.root, stack_id)
    }

    pub fn collect_active_stacks(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        collect_stacks_recursive(&self.root, &mut out);
        out
    }

    pub fn find_panel_slot(&self, slot_id: &str) -> Option<&LayoutNode> {
        find_panel_slot_recursive(&self.root, slot_id)
    }

    pub fn compile_workspace_layout(
        &mut self,
        compiled_slots: &HashMap<String, crate::workspace::CompiledPanelSlot>,
        details_open: bool,
        side_overlay: bool,
    ) {
        let mut expand_requests: Vec<(String, String)> = Vec::new();
        compile_panel_slots_recursive(&mut self.root, compiled_slots, &mut expand_requests);
        apply_details_override_recursive(&mut self.root, details_open, side_overlay);
        if side_overlay && details_open {
            expand_requests.push((
                "workspace".to_string(),
                crate::workspace::DETAILS_BLOCK_ID.to_string(),
            ));
        }
        for (target_container, winner_id) in expand_requests {
            hide_siblings_in_target(&mut self.root, &target_container, &winner_id);
        }
    }
}

fn find_panel_slot_recursive<'a>(node: &'a LayoutNode, slot_id: &str) -> Option<&'a LayoutNode> {
    match node {
        LayoutNode::PanelSlot { id, slot, .. } if id == slot_id || slot == slot_id => Some(node),
        LayoutNode::Row { children, .. }
        | LayoutNode::Column { children, .. }
        | LayoutNode::Stack { children, .. } => children
            .iter()
            .find_map(|c| find_panel_slot_recursive(c, slot_id)),
        _ => None,
    }
}

fn compile_panel_slots_recursive(
    node: &mut LayoutNode,
    compiled_slots: &HashMap<String, crate::workspace::CompiledPanelSlot>,
    expand_requests: &mut Vec<(String, String)>,
) {
    match node {
        LayoutNode::Row { children, .. }
        | LayoutNode::Column { children, .. }
        | LayoutNode::Stack { children, .. } => {
            for child in children {
                compile_panel_slots_recursive(child, compiled_slots, expand_requests);
            }
        }
        LayoutNode::PanelSlot {
            id,
            slot,
            expand_target,
            size,
            flex,
            background,
            hidden,
            ..
        } => {
            let Some(compiled) = compiled_slots.get(slot).or_else(|| compiled_slots.get(id)) else {
                return;
            };
            let mut stack_children = Vec::with_capacity(compiled.panels.len() + 1);
            stack_children.push(LayoutNode::Block {
                id: crate::workspace::LAUNCHER_BLOCK_ID.to_string(),
                size: None,
                flex: Some(1.0),
                padding: None,
                background: background.clone(),
                hidden: false,
                content: BlockContent::Mod {
                    mod_name: crate::workspace::LAUNCHER_MOD_KEY.to_string(),
                    props: serde_json::json!({ "slot": slot }),
                },
            });
            for (mod_name, static_props) in &compiled.panels {
                stack_children.push(LayoutNode::Block {
                    id: format!("panel-{mod_name}"),
                    size: None,
                    flex: Some(1.0),
                    padding: None,
                    background: background.clone(),
                    hidden: false,
                    content: BlockContent::Mod {
                        mod_name: mod_name.clone(),
                        props: static_props.clone(),
                    },
                });
            }
            if compiled.expanded && compiled.open {
                let target = expand_target
                    .clone()
                    .unwrap_or_else(|| "workspace".to_string());
                expand_requests.push((target, id.clone()));
            }
            let next_size = if compiled.expanded && compiled.open {
                None
            } else {
                *size
            };
            let next_flex = if compiled.expanded && compiled.open {
                Some(1.0)
            } else {
                *flex
            };
            let next_hidden = if compiled.open { false } else { true };
            let _ = hidden;
            *node = LayoutNode::Stack {
                id: id.clone(),
                size: next_size,
                flex: next_flex,
                background: background.clone(),
                hidden: next_hidden,
                active: compiled.active_block_id.clone(),
                children: stack_children,
            };
        }
        LayoutNode::Block { .. } => {}
    }
}

fn apply_details_override_recursive(node: &mut LayoutNode, details_open: bool, side_overlay: bool) {
    match node {
        LayoutNode::Row { children, .. }
        | LayoutNode::Column { children, .. }
        | LayoutNode::Stack { children, .. } => {
            for child in children {
                apply_details_override_recursive(child, details_open, side_overlay);
            }
        }
        LayoutNode::Block {
            id,
            size,
            flex,
            hidden,
            ..
        } if id == crate::workspace::DETAILS_BLOCK_ID => {
            *hidden = !details_open;
            if details_open && side_overlay {
                *size = None;
                *flex = Some(1.0);
            }
        }
        _ => {}
    }
}

fn hide_siblings_in_target(node: &mut LayoutNode, target_id: &str, winner_id: &str) {
    match node {
        LayoutNode::Row { id, children, .. } | LayoutNode::Column { id, children, .. } => {
            if id == target_id {
                for child in children.iter_mut() {
                    if node_id(child) != winner_id {
                        set_node_hidden(child, true);
                    }
                }
                return;
            }
            for child in children {
                hide_siblings_in_target(child, target_id, winner_id);
            }
        }
        LayoutNode::Stack { children, .. } => {
            for child in children {
                hide_siblings_in_target(child, target_id, winner_id);
            }
        }
        _ => {}
    }
}

fn set_node_hidden(node: &mut LayoutNode, value: bool) {
    match node {
        LayoutNode::Row { hidden, .. }
        | LayoutNode::Column { hidden, .. }
        | LayoutNode::Stack { hidden, .. }
        | LayoutNode::Block { hidden, .. }
        | LayoutNode::PanelSlot { hidden, .. } => *hidden = value,
    }
}

fn validate_node(node: &LayoutNode, seen: &mut HashSet<String>) -> Result<()> {
    let id = node_id(node);
    if id.trim().is_empty() {
        bail!("布局节点缺少非空 id");
    }
    if !seen.insert(id.to_string()) {
        bail!("布局树存在重复节点 id: {id}");
    }
    match node {
        LayoutNode::Row { children, .. }
        | LayoutNode::Column { children, .. }
        | LayoutNode::Stack { children, .. } => {
            for c in children {
                validate_node(c, seen)?;
            }
        }
        LayoutNode::Block { content, .. } => match content {
            BlockContent::Mod { mod_name, .. } if mod_name.trim().is_empty() => {
                bail!("block `{id}` 缺少 content.mod 或 content.extension");
            }
            BlockContent::Tab { tab, .. } if tab.trim().is_empty() => {
                bail!("block `{id}` 缺少 content.tab");
            }
            _ => {}
        },
        LayoutNode::PanelSlot { slot, profiles, .. } => {
            if slot.trim().is_empty() {
                bail!("panel_slot `{id}` 缺少非空 slot");
            }
            for (profile_key, profile) in profiles {
                for pref in &profile.panels {
                    if pref.mod_name.trim().is_empty() {
                        bail!(
                            "panel_slot `{id}` 的 profile `{profile_key}` 存在空 mod/extension 名称"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn node_id(node: &LayoutNode) -> &str {
    match node {
        LayoutNode::Row { id, .. }
        | LayoutNode::Column { id, .. }
        | LayoutNode::Stack { id, .. }
        | LayoutNode::Block { id, .. }
        | LayoutNode::PanelSlot { id, .. } => id,
    }
}

fn apply_clicks_recursive(node: &mut LayoutNode, clicks: &LayoutClickState) {
    match node {
        LayoutNode::Row {
            id,
            size,
            hidden,
            children,
            ..
        }
        | LayoutNode::Column {
            id,
            size,
            hidden,
            children,
            ..
        } => {
            if let Some(h) = clicks.hidden.get(id) {
                *hidden = *h;
            }
            if let Some(px) = clicks.sizes.get(id) {
                *size = Some(NodeSize::PxObj { px: *px });
            }
            for c in children {
                apply_clicks_recursive(c, clicks);
            }
        }
        LayoutNode::Stack {
            id,
            size,
            hidden,
            active,
            children,
            ..
        } => {
            if let Some(h) = clicks.hidden.get(id) {
                *hidden = *h;
            }
            if let Some(px) = clicks.sizes.get(id) {
                *size = Some(NodeSize::PxObj { px: *px });
            }
            if let Some(act) = clicks.active_stacks.get(id) {
                *active = act.clone();
            }
            for c in children {
                apply_clicks_recursive(c, clicks);
            }
        }
        LayoutNode::Block {
            id, size, hidden, ..
        }
        | LayoutNode::PanelSlot {
            id, size, hidden, ..
        } => {
            if let Some(h) = clicks.hidden.get(id) {
                *hidden = *h;
            }
            if let Some(px) = clicks.sizes.get(id) {
                *size = Some(NodeSize::PxObj { px: *px });
            }
        }
    }
}

fn apply_patch_recursive(node: &mut LayoutNode, target_id: &str, patch: &NodePatch) {
    match node {
        LayoutNode::Row {
            id,
            size,
            gap,
            padding,
            background,
            pane,
            hidden,
            children,
            ..
        }
        | LayoutNode::Column {
            id,
            size,
            gap,
            padding,
            background,
            pane,
            hidden,
            children,
            ..
        } => {
            if id == target_id {
                if let Some(h) = patch.hidden {
                    *hidden = h;
                }
                if let Some(s) = patch.size {
                    *size = Some(s);
                }
                if let Some(g) = patch.gap {
                    *gap = Some(g);
                }
                if let Some(p) = patch.padding {
                    *padding = Some(p);
                }
                if let Some(bg) = &patch.background {
                    *background = Some(bg.clone());
                }
                if let (Some(pf), Some(pp)) = (pane.as_mut(), patch.pane.as_ref()) {
                    if let Some(g) = pp.gap {
                        pf.gap = g;
                    }
                    if let Some(r) = pp.radius {
                        pf.radius = r;
                    }
                    if let Some(v) = pp.veil {
                        pf.veil = v;
                    }
                }
            }
            for c in children {
                apply_patch_recursive(c, target_id, patch);
            }
        }
        LayoutNode::Stack {
            id,
            size,
            background,
            hidden,
            children,
            ..
        } => {
            if id == target_id {
                if let Some(h) = patch.hidden {
                    *hidden = h;
                }
                if let Some(s) = patch.size {
                    *size = Some(s);
                }
                if let Some(bg) = &patch.background {
                    *background = Some(bg.clone());
                }
            }
            for c in children {
                apply_patch_recursive(c, target_id, patch);
            }
        }
        LayoutNode::Block {
            id,
            size,
            padding,
            background,
            hidden,
            content,
            ..
        } => {
            if id == target_id {
                if let Some(h) = patch.hidden {
                    *hidden = h;
                }
                if let Some(s) = patch.size {
                    *size = Some(s);
                }
                if let Some(p) = patch.padding {
                    *padding = Some(p);
                }
                if let Some(bg) = &patch.background {
                    *background = Some(bg.clone());
                }
                if let (BlockContent::Tab { pane, .. }, Some(pp)) = (content, patch.pane.as_ref()) {
                    if let Some(g) = pp.gap {
                        pane.gap = g;
                    }
                    if let Some(r) = pp.radius {
                        pane.radius = r;
                    }
                    if let Some(v) = pp.veil {
                        pane.veil = v;
                    }
                }
            }
        }
        LayoutNode::PanelSlot {
            id,
            size,
            background,
            hidden,
            ..
        } => {
            if id == target_id {
                if let Some(h) = patch.hidden {
                    *hidden = h;
                }
                if let Some(s) = patch.size {
                    *size = Some(s);
                }
                if let Some(bg) = &patch.background {
                    *background = Some(bg.clone());
                }
            }
        }
    }
}

fn find_hidden_recursive(node: &LayoutNode, target_id: &str) -> Option<bool> {
    match node {
        LayoutNode::Row {
            id,
            hidden,
            children,
            ..
        }
        | LayoutNode::Column {
            id,
            hidden,
            children,
            ..
        }
        | LayoutNode::Stack {
            id,
            hidden,
            children,
            ..
        } => {
            if id == target_id {
                return Some(*hidden);
            }
            children
                .iter()
                .find_map(|c| find_hidden_recursive(c, target_id))
        }
        LayoutNode::Block { id, hidden, .. } | LayoutNode::PanelSlot { id, hidden, .. } => {
            if id == target_id {
                Some(*hidden)
            } else {
                None
            }
        }
    }
}

fn find_size_recursive(node: &LayoutNode, target_id: &str) -> Option<f32> {
    match node {
        LayoutNode::Row {
            id, size, children, ..
        }
        | LayoutNode::Column {
            id, size, children, ..
        }
        | LayoutNode::Stack {
            id, size, children, ..
        } => {
            if id == target_id {
                return size.and_then(|s| s.as_px());
            }
            children
                .iter()
                .find_map(|c| find_size_recursive(c, target_id))
        }
        LayoutNode::Block { id, size, .. } | LayoutNode::PanelSlot { id, size, .. } => {
            if id == target_id {
                size.and_then(|s| s.as_px())
            } else {
                None
            }
        }
    }
}

fn find_stack_recursive(node: &LayoutNode, stack_id: &str) -> Option<String> {
    match node {
        LayoutNode::Stack {
            id,
            active,
            children,
            ..
        } => {
            if id == stack_id {
                return Some(active.clone());
            }
            children
                .iter()
                .find_map(|c| find_stack_recursive(c, stack_id))
        }
        LayoutNode::Row { children, .. } | LayoutNode::Column { children, .. } => children
            .iter()
            .find_map(|c| find_stack_recursive(c, stack_id)),
        LayoutNode::Block { .. } | LayoutNode::PanelSlot { .. } => None,
    }
}

fn collect_stacks_recursive(node: &LayoutNode, out: &mut HashMap<String, String>) {
    match node {
        LayoutNode::Stack {
            id,
            active,
            children,
            ..
        } => {
            out.insert(id.clone(), active.clone());
            for c in children {
                collect_stacks_recursive(c, out);
            }
        }
        LayoutNode::Row { children, .. } | LayoutNode::Column { children, .. } => {
            for c in children {
                collect_stacks_recursive(c, out);
            }
        }
        LayoutNode::Block { .. } | LayoutNode::PanelSlot { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_document_roundtrips_canonical_json() {
        let doc: LayoutDocument =
            serde_json::from_str(include_str!("../../../defaults/layouts/main.json")).unwrap();
        let mut val = serde_json::to_value(&doc).unwrap();
        val.sort_all_objects();
        let bytes = serde_json::to_vec(&val).unwrap();
        let reparsed: LayoutDocument = serde_json::from_slice(&bytes).unwrap();
        reparsed.validate().unwrap();
        assert_eq!(reparsed.name, "main");
    }

    #[test]
    fn extension_layout_output_is_explicit_and_scoped_to_references() {
        use serde_json::json;

        let props = json!({"mod": "user", "extension": 1, "content": {"mod": "nested"}});
        let doc: LayoutDocument = serde_json::from_value(json!({
            "name": "mixed", "colors": {"mod": "blue"},
            "root": {"type": "row", "id": "root", "children": [
                {"type": "block", "id": "chat", "content": {"extension": "chat", "props": props}},
                {"type": "panel_slot", "id": "side", "slot": "side", "profiles": {
                    "default": {"panels": [{"mod": "first"}]},
                    "custom": {"panels": [{"extension": "second", "props": props}]}
                }},
                {"type": "block", "id": "tab", "content": {"tab": "active", "pane": {"header": {"extension": "header"}}}}
            ]},
            "floating": [{"id": "float", "edge": "right", "align": "top", "content": {"extension": "tools"}}]
        })).unwrap();
        doc.validate().unwrap();
        let legacy = serde_json::to_value(&doc).unwrap();
        let new = doc.to_extension_json().unwrap();
        for (path, name) in [
            ("/root/children/0/content", "chat"),
            ("/root/children/1/profiles/default/panels/0", "first"),
            ("/root/children/1/profiles/custom/panels/0", "second"),
            ("/root/children/2/content/pane/header", "header"),
            ("/floating/0/content", "tools"),
        ] {
            let old_ref = legacy.pointer(path).unwrap();
            let new_ref = new.pointer(path).unwrap();
            assert_eq!(old_ref["mod"], name);
            assert!(old_ref.get("extension").is_none());
            assert_eq!(new_ref["extension"], name);
            assert!(new_ref.get("mod").is_none());
        }
        assert_eq!(new["root"]["children"][0]["content"]["props"], props);
        assert_eq!(new["colors"]["mod"], "blue");
        let reparsed: LayoutDocument = serde_json::from_value(new).unwrap();
        assert_eq!(serde_json::to_value(reparsed).unwrap(), legacy);
    }

    #[test]
    fn conflicting_references_cannot_fall_back_to_tab_or_hide_in_a_profile() {
        use serde_json::json;

        let conflict = json!({"mod": "x", "extension": "x", "tab": "active"});
        #[derive(Deserialize)]
        struct Flattened {
            #[serde(flatten)]
            _content: BlockContent,
        }
        assert!(serde_json::from_value::<Flattened>(json!({"extension": "x"})).is_ok());
        assert!(serde_json::from_value::<Flattened>(conflict.clone()).is_err());
        assert!(
            serde_json::from_value::<LayoutNode>(json!({
                "type": "block", "id": "chat", "content": conflict
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<FloatingBlock>(json!({
                "id": "float", "edge": "right", "align": "top", "content": conflict
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<LayoutNode>(json!({
                "type": "panel_slot", "id": "side", "slot": "side", "profiles": {
                    "custom": {"panels": [{"extension": "x", "mod": "y"}]}
                }
            }))
            .is_err()
        );
    }

    #[test]
    fn layout_validate_rejects_path_traversal_names() {
        let mut doc: LayoutDocument =
            serde_json::from_str(include_str!("../../../defaults/layouts/main.json")).unwrap();
        for bad in ["", "../settings", "a/b", "a\\b", ".hidden", "foo bar"] {
            doc.name = bad.to_string();
            assert!(doc.validate().is_err(), "expected error for name `{bad}`");
        }
        doc.name = "my_custom-layout2".to_string();
        doc.validate().unwrap();
    }

    #[test]
    fn panel_slot_compiles_into_pure_content_stack_and_supports_expand() {
        let mut doc: LayoutDocument = serde_json::from_value(serde_json::json!({
            "name": "main",
            "title": "ewe",
            "root": {
                "type": "row",
                "id": "app-root",
                "flex": 1,
                "children": [
                    { "type": "block", "id": "navigator", "size": { "px": 264 }, "content": { "mod": "navigator" } },
                    {
                        "type": "row",
                        "id": "workspace",
                        "flex": 1,
                        "children": [
                            { "type": "block", "id": "workspace-primary", "flex": 1, "content": { "mod": "conversation" } },
                            { "type": "block", "id": "pane-details", "size": { "px": 260 }, "hidden": true, "content": { "mod": "details" } },
                            {
                                "type": "panel_slot",
                                "id": "workspace-side",
                                "slot": "workspace-side",
                                "expandTarget": "workspace",
                                "size": { "px": 400 },
                                "hidden": true,
                                "profiles": {
                                    "default": { "panels": [{ "mod": "subagent-pane" }] }
                                }
                            }
                        ]
                    }
                ]
            }
        }))
        .unwrap();
        doc.validate().unwrap();
        let mut slots = HashMap::new();
        slots.insert(
            "workspace-side".to_string(),
            crate::workspace::CompiledPanelSlot {
                open: true,
                expanded: true,
                active_block_id: "panel-subagent-pane".to_string(),
                panels: vec![("subagent-pane".to_string(), serde_json::json!({}))],
            },
        );
        doc.compile_workspace_layout(&slots, false, false);
        assert_eq!(doc.find_node_hidden("navigator"), Some(false));
        assert_eq!(doc.find_node_hidden("workspace-primary"), Some(true));
        assert_eq!(doc.find_node_hidden("pane-details"), Some(true));
        assert_eq!(doc.find_node_hidden("workspace-side"), Some(false));
        assert_eq!(doc.find_node_size_px("workspace-side"), None);
        assert_eq!(
            doc.find_stack_active("workspace-side").as_deref(),
            Some("panel-subagent-pane")
        );
    }
}
