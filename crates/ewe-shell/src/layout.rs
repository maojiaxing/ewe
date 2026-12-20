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
    #[serde(rename = "mod")]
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
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BlockContent {
    Mod {
        #[serde(rename = "mod")]
        mod_name: String,
        #[serde(default)]
        props: serde_json::Value,
    },
    Tab {
        tab: String, // e.g. "active"
        #[serde(default)]
        pane: PaneFrame,
    },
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
                bail!("floating `{}` 缺少 content.mod", fl.id);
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
                bail!("block `{id}` 缺少 content.mod");
            }
            BlockContent::Tab { tab, .. } if tab.trim().is_empty() => {
                bail!("block `{id}` 缺少 content.tab");
            }
            _ => {}
        },
    }
    Ok(())
}

pub fn node_id(node: &LayoutNode) -> &str {
    match node {
        LayoutNode::Row { id, .. }
        | LayoutNode::Column { id, .. }
        | LayoutNode::Stack { id, .. }
        | LayoutNode::Block { id, .. } => id,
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
        LayoutNode::Block { id, hidden, .. } => {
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
        LayoutNode::Block { id, size, .. } => {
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
        LayoutNode::Block { .. } => None,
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
        LayoutNode::Block { .. } => {}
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
    fn default_studio_layout_parses_and_validates() {
        let doc: LayoutDocument =
            serde_json::from_str(include_str!("../../../defaults/layouts/studio.json")).unwrap();
        assert_eq!(doc.name, "studio");
        doc.validate().unwrap();
        assert_eq!(doc.find_node_hidden("toolbox"), Some(false));
        assert_eq!(doc.find_node_size_px("toolbox"), Some(360.0));
        assert_eq!(doc.find_node_size_px("navigator"), Some(280.0));
        assert_eq!(doc.find_node_size_px("studio-topbar"), Some(38.0));
        assert_eq!(doc.find_node_size_px("studio-statusbar"), Some(28.0));
        assert_eq!(
            doc.find_stack_active("studio-surface").as_deref(),
            Some("surface-agent")
        );
        assert_eq!(
            doc.find_stack_active("toolbox").as_deref(),
            Some("studio-activity")
        );
    }
}
