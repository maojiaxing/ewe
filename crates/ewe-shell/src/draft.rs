//! 会话统计草稿的纯内存模板与校验。文件清单、磁盘冲突和基线由宿主检查。

use crate::layout::{
    BlockContent, LayoutDocument, LayoutNode, LayoutOptionDef, NodePatch, NodeSize,
    PanelSlotPanelRef, node_id,
};
use anyhow::{Result, anyhow, ensure};
use nsh_core::access::Capabilities;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

pub const SCENARIO: &str = "session-count-reactivity";
pub const SLOT: &str = "workspace-side";
const HOST: [&str; 2] = ["v1.agent.active.get", "v1.theme.get"];

/// 宿主能力的风险分级（用于泛化 Mod 草稿与正式启用时的权限校验与审批分层）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityTier {
    /// Tier 0：默认只读安全集（主题、脱敏会话计数、布局元信息、只读项目/Bot 列表）
    Tier0SafeRead,
    /// Tier 1：完整只读业务数据（会话列表与正文、终端状态查询）
    Tier1BusinessRead,
    /// Tier 2：带副作用的写/执行能力（发送消息、终端写入、审批、命令执行、修改配置）
    Tier2WriteExec,
    /// 未登记或通配符能力（一律拒绝自动放行）
    Denied,
}

pub fn classify_host_capability(method: &str) -> CapabilityTier {
    if method.contains('*') || method.trim().is_empty() {
        return CapabilityTier::Denied;
    }
    match method {
        "v1.theme.get"
        | "v1.agent.active.get"
        | "v1.shell.state.get"
        | "v1.state.get"
        | "v1.layout.get"
        | "v1.projects.list"
        | "v1.bots.list"
        | "v1.workspace.mode.get"
        | "v1.workspace.panels.list" => CapabilityTier::Tier0SafeRead,
        "v1.agent.sessions.list"
        | "v1.agent.session.get"
        | "v1.agent.subagent.get"
        | "v1.activity.list"
        | "v1.terminal.list" => CapabilityTier::Tier1BusinessRead,
        m if m.starts_with("v1.") => CapabilityTier::Tier2WriteExec,
        _ => CapabilityTier::Denied,
    }
}

/// 校验泛化 Mod 清单（支持多文件与按最高允许风险等级裁剪 `capabilities.host`）。
pub fn validate_manifest_with_tier(
    name: &str,
    bytes: &[u8],
    max_tier: CapabilityTier,
) -> Result<Value> {
    validate_name(name)?;
    let manifest: Manifest =
        serde_json::from_slice(bytes).map_err(|_| anyhow!("mod.json 格式或字段不符合规范"))?;
    let raw: Value = serde_json::from_slice(bytes).map_err(|_| anyhow!("mod.json 格式无效"))?;
    ensure!(
        raw.is_object() && raw["capabilities"].is_object(),
        "mod.json 及权限声明必须是对象"
    );
    ensure!(
        manifest.id == mod_id(name) && manifest.name == name,
        "mod.json 的标识或名称不符"
    );
    ensure!(
        manifest.entry == "index.tsx" || manifest.entry == "index.ts",
        "mod.json 入口必须是 index.tsx 或 index.ts"
    );
    let mut seen = std::collections::HashSet::new();
    for method in &manifest.capabilities.host {
        ensure!(seen.insert(method.as_str()), "权限声明中存在重复方法");
        let tier = classify_host_capability(method);
        ensure!(
            tier != CapabilityTier::Denied && tier <= max_tier,
            "权限 `{method}` 超出本次允许的风险等级"
        );
    }
    Capabilities::from_json(&raw["capabilities"])
        .map(|caps| caps.to_json())
        .map_err(|_| anyhow!("权限声明无效"))
}
const SOURCE: &str = r#"import { mount, Text } from "nsh";
import { agent, theme } from "ewe";
import { View } from "ewe/ui";

function SessionStats() {
  const colors = theme();
  return (
    <View testID="session-count" class="flex-1 p-4" style={{ backgroundColor: colors.chrome }}>
      <Text style={{ color: colors.foreground }}>{`会话 ${agent.sessions().length}`}</Text>
    </View>
  );
}

mount(SessionStats);
"#;

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "Mod 名称须以英文字母或数字开头，仅含英文字母、数字、短横线或下划线，最多 64 个字符"
    );
    let lower = name.to_ascii_lowercase();
    ensure!(
        !matches!(lower.as_str(), "con" | "prn" | "aux" | "nul")
            && !matches!(
                lower.as_bytes(),
                [b'c', b'o', b'm', b'0'..=b'9'] | [b'l', b'p', b't', b'0'..=b'9']
            ),
        "Mod 名称不能使用系统保留名"
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    id: String,
    name: String,
    version: String,
    entry: String,
    capabilities: Permissions,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Permissions {
    host: Vec<String>,
}

fn mod_id(name: &str) -> String {
    format!("mod.local.{name}")
}

pub fn template(name: &str) -> BTreeMap<String, Vec<u8>> {
    let manifest = Manifest {
        id: mod_id(name),
        name: name.to_owned(),
        version: "0.1.0".into(),
        entry: "index.tsx".into(),
        capabilities: Permissions {
            host: HOST.map(String::from).into(),
        },
    };
    BTreeMap::from([
        (
            "mod.json".into(),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        ),
        ("index.tsx".into(), SOURCE.as_bytes().to_vec()),
    ])
}

pub fn validate_manifest(name: &str, bytes: &[u8]) -> Result<Value> {
    validate_name(name)?;
    // 结构体拒绝重复键，额外检查对象形状以拒绝 Serde 也能解码的按序数组。
    let manifest: Manifest = serde_json::from_slice(bytes)
        .map_err(|_| anyhow!("mod.json 格式或字段不符合会话统计模板"))?;
    let raw: Value = serde_json::from_slice(bytes).map_err(|_| anyhow!("mod.json 格式无效"))?;
    ensure!(
        raw.is_object() && raw["capabilities"].is_object(),
        "mod.json 及权限声明必须是对象"
    );
    ensure!(
        manifest.id == mod_id(name) && manifest.name == name && manifest.version == "0.1.0",
        "mod.json 的标识、名称或版本与模板不符"
    );
    ensure!(
        manifest.entry == "index.tsx",
        "mod.json 入口必须是 index.tsx"
    );
    let host = manifest.capabilities.host;
    ensure!(
        host.len() == HOST.len() && HOST.iter().all(|&method| host.iter().any(|h| h == method)),
        "仅允许读取当前会话和主题，且不得缺少或重复声明权限"
    );
    Capabilities::from_json(&raw["capabilities"])
        .map(|caps| caps.to_json())
        .map_err(|_| anyhow!("会话统计权限声明无效"))
}

struct Candidate<'a> {
    name: &'a str,
    id: String,
    layout: String,
}

impl Candidate<'_> {
    fn check_id(&self, id: &str) -> Result<()> {
        ensure!(
            ![self.name, &self.id, &self.layout]
                .iter()
                .any(|new| new.eq_ignore_ascii_case(id)),
            "新增 Mod 或布局标识与现有布局冲突"
        );
        Ok(())
    }

    fn derive(&self, source: &LayoutDocument) -> Result<LayoutDocument> {
        ensure!(source.name == "main", "仅支持从主布局创建草稿");
        self.check_id(&source.name)?;
        for floating in &source.floating {
            self.check_id(&floating.id)?;
            if let Some(key) = floating.content.mod_name() {
                self.check_id(key)?;
            }
        }
        let mut doc = source.clone();
        doc.name.clone_from(&self.layout);
        ensure!(
            self.expose(&mut doc.root, &doc.options)?,
            "主布局缺少右栏占位区块"
        );
        doc.validate().map_err(|_| anyhow!("派生布局校验失败"))?;
        Ok(doc)
    }

    // 访问全部分支检查冲突和 Stack，只有目标路径需要验证可见性。
    fn expose(
        &self,
        node: &mut LayoutNode,
        options: &HashMap<String, LayoutOptionDef>,
    ) -> Result<bool> {
        self.check_id(node_id(node))?;
        let (children, active, hidden, size) = match node {
            LayoutNode::PanelSlot {
                id,
                slot,
                hidden,
                size,
                profiles,
                ..
            } => {
                for profile in profiles.values() {
                    for pref in &profile.panels {
                        self.check_id(&pref.mod_name)?;
                    }
                }
                if id != SLOT && slot != SLOT {
                    return Ok(false);
                }
                check_visibility(id, *size, options)?;
                *hidden = false;
                let default_profile = profiles.entry("default".to_string()).or_default();
                default_profile.default_open = true;
                default_profile.default_panel = Some(self.name.to_string());
                default_profile.panels.insert(
                    0,
                    PanelSlotPanelRef {
                        mod_name: self.name.to_string(),
                        when: None,
                        props: Value::Null,
                    },
                );
                return Ok(true);
            }
            LayoutNode::Block {
                id,
                content,
                hidden,
                size,
                ..
            } => {
                if let BlockContent::Tab { pane, .. } = content
                    && let Some(header) = &pane.header
                {
                    self.check_id(&header.mod_name)?;
                }
                if let Some(key) = content.mod_name() {
                    self.check_id(key)?;
                }
                if id != SLOT {
                    return Ok(false);
                }
                let BlockContent::Mod { mod_name, props } = content else {
                    anyhow::bail!("右栏不是默认占位区块");
                };
                ensure!(
                    mod_name == SLOT
                        && (props.is_null() || props.as_object().is_some_and(|obj| obj.is_empty())),
                    "右栏已有自定义内容"
                );
                check_visibility(id, *size, options)?;
                *hidden = false;
                self.name.clone_into(mod_name);
                return Ok(true);
            }
            LayoutNode::Row {
                children,
                hidden,
                size,
                pane,
                ..
            }
            | LayoutNode::Column {
                children,
                hidden,
                size,
                pane,
                ..
            } => {
                if let Some(header) = pane.as_ref().and_then(|p| p.header.as_ref()) {
                    self.check_id(&header.mod_name)?;
                }
                (children, None, *hidden, *size)
            }
            LayoutNode::Stack {
                id,
                children,
                active,
                hidden,
                size,
                ..
            } => {
                ensure!(
                    children.iter().any(|c| node_id(c) == active.as_str()),
                    "布局堆叠容器未选中有效子节点"
                );
                if id == SLOT {
                    for child in children.iter_mut() {
                        self.check_id(node_id(child))?;
                        if let LayoutNode::Block { content, .. } = child
                            && let Some(key) = content.mod_name()
                        {
                            self.check_id(key)?;
                        }
                    }
                    check_visibility(id, *size, options)?;
                    return Ok(true);
                }
                (children, Some(active.as_str()), *hidden, *size)
            }
        };
        let mut found = false;
        for child in children {
            if self.expose(child, options)? {
                ensure!(
                    !hidden && active.is_none_or(|id| id == node_id(child)),
                    "右栏的父容器已隐藏或未选中右栏所在分支"
                );
                found = true;
            }
        }
        if found {
            check_visibility(node_id(node), size, options)?;
        }
        Ok(found)
    }
}

fn check_visibility(
    id: &str,
    size: Option<NodeSize>,
    options: &HashMap<String, LayoutOptionDef>,
) -> Result<()> {
    let visible_size = |size: Option<NodeSize>| {
        size.is_none_or(|s| {
            let n = match s {
                NodeSize::PxObj { px } | NodeSize::PxNumber(px) => px,
                NodeSize::WeightObj { weight } => weight,
            };
            n.is_finite() && n > 0.0
        })
    };
    ensure!(visible_size(size), "右栏或父容器尺寸无效");
    let hides = |patches: &HashMap<String, NodePatch>| {
        patches
            .get(id)
            .is_some_and(|p| p.hidden == Some(true) || !visible_size(p.size))
    };
    ensure!(
        !options.values().any(|def| match def {
            LayoutOptionDef::Switch { set, .. } => hides(set),
            LayoutOptionDef::Choice { set, .. } => set.values().any(hides),
        }),
        "布局选项可能隐藏右栏或父容器"
    );
    Ok(())
}

pub fn derive_layout(
    authored: &LayoutDocument,
    effective: &LayoutDocument,
    name: &str,
    block: &str,
) -> Result<LayoutDocument> {
    validate_name(name)?;
    ensure!(block == SLOT, "仅支持主布局的右栏占位区块");
    let candidate = Candidate {
        name,
        id: mod_id(name),
        layout: format!("main-{name}"),
    };
    // 当前点击状态可能隐藏父节点或改变堆叠选择，不将这些状态写入新布局。
    candidate.derive(effective)?;
    candidate.derive(authored)
}

/// 泛化版派生布局：支持任意现有 `block` 槽位（`allow_replace_existing = false` 时拒绝覆盖已有自定义槽位）。
pub fn derive_layout_for_block(
    authored: &LayoutDocument,
    effective: &LayoutDocument,
    name: &str,
    block: &str,
    allow_replace_existing: bool,
) -> Result<(LayoutDocument, bool)> {
    validate_name(name)?;
    ensure!(!block.is_empty(), "目标槽位 ID 不能为空");
    let layout_name = format!("{}-{name}", authored.name);
    let check_and_patch = |source: &LayoutDocument| -> Result<(LayoutDocument, bool)> {
        let mut doc = source.clone();
        doc.name = layout_name.clone();
        let mut replaced_existing = false;
        let found = patch_block_node(
            &mut doc.root,
            &doc.options,
            block,
            name,
            allow_replace_existing,
            &mut replaced_existing,
        )?;
        ensure!(found, "布局中未找到目标槽位 `{block}`");
        doc.validate().map_err(|_| anyhow!("派生布局校验失败"))?;
        Ok((doc, replaced_existing))
    };
    check_and_patch(effective)?;
    check_and_patch(authored)
}

fn patch_block_node(
    node: &mut LayoutNode,
    options: &HashMap<String, LayoutOptionDef>,
    target_block: &str,
    mod_name_new: &str,
    allow_replace_existing: bool,
    replaced_existing: &mut bool,
) -> Result<bool> {
    let (children, active, hidden, size) = match node {
        LayoutNode::PanelSlot {
            id,
            slot,
            hidden,
            size,
            profiles,
            ..
        } => {
            if id != target_block && slot != target_block {
                return Ok(false);
            }
            check_visibility(id, *size, options)?;
            *hidden = false;
            let default_profile = profiles.entry("default".to_string()).or_default();
            default_profile.default_open = true;
            default_profile.default_panel = Some(mod_name_new.to_string());
            default_profile.panels.insert(
                0,
                PanelSlotPanelRef {
                    mod_name: mod_name_new.to_string(),
                    when: None,
                    props: Value::Null,
                },
            );
            return Ok(true);
        }
        LayoutNode::Block {
            id,
            content,
            hidden,
            size,
            ..
        } => {
            if id != target_block {
                return Ok(false);
            }
            let BlockContent::Mod { mod_name, .. } = content else {
                anyhow::bail!("目标槽位 `{target_block}` 不是 Mod 区块");
            };
            let is_placeholder = mod_name == target_block && target_block == SLOT;
            if !is_placeholder {
                ensure!(
                    allow_replace_existing,
                    "目标槽位 `{target_block}` 已挂载 `{mod_name}`，需显式确认替换"
                );
                *replaced_existing = true;
            }
            check_visibility(id, *size, options)?;
            *hidden = false;
            mod_name_new.clone_into(mod_name);
            return Ok(true);
        }
        LayoutNode::Row {
            children,
            hidden,
            size,
            ..
        }
        | LayoutNode::Column {
            children,
            hidden,
            size,
            ..
        } => (children, None, *hidden, *size),
        LayoutNode::Stack {
            id,
            children,
            active,
            hidden,
            size,
            ..
        } => {
            ensure!(
                children.iter().any(|c| node_id(c) == active.as_str()),
                "布局堆叠容器未选中有效子节点"
            );
            if id == target_block {
                check_visibility(id, *size, options)?;
                return Ok(true);
            }
            (children, Some(active.as_str()), *hidden, *size)
        }
    };
    let mut found = false;
    for child in children {
        if patch_block_node(
            child,
            options,
            target_block,
            mod_name_new,
            allow_replace_existing,
            replaced_existing,
        )? {
            ensure!(
                !hidden && active.is_none_or(|id| id == node_id(child)),
                "目标槽位的父容器已隐藏或未选中该分支"
            );
            found = true;
        }
    }
    if found {
        check_visibility(node_id(node), size, options)?;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NAME: &str = "session-stats";

    fn main_layout() -> LayoutDocument {
        serde_json::from_str(include_str!("../../../defaults/layouts/main.json")).unwrap()
    }

    #[test]
    fn single_segment_names_only() {
        for name in [
            "",
            ".",
            "..",
            "../x",
            "x/y",
            "x\\y",
            "x:y",
            ".cache",
            "-x",
            "x\n",
            "NUL",
            "com1",
            "Lpt9",
            &"x".repeat(65),
        ] {
            assert!(validate_name(name).is_err());
        }
        validate_name(NAME).unwrap();
    }

    #[test]
    fn template_has_only_two_files_and_normalized_read_permissions() {
        let files = template(NAME);
        assert_eq!(files.len(), 2);
        let source = std::str::from_utf8(&files["index.tsx"]).unwrap();
        assert!(source.contains("<View testID=\"session-count\""));
        assert!(source.contains("<Text ") && source.contains("agent.sessions().length"));
        let expected = validate_manifest(NAME, &files["mod.json"]).unwrap();
        assert_eq!(expected["host"], json!(HOST));
        assert_eq!(expected["fs"]["write"], json!([]));
        let manifest: Value = serde_json::from_slice(&files["mod.json"]).unwrap();
        let (actual, dropped) = Capabilities::from_json_lenient(&manifest["capabilities"]).unwrap();
        assert!(dropped.is_empty());
        assert_eq!(expected, actual.to_json());
    }

    #[test]
    fn reject_extra_fields_duplicate_keys_and_permission_changes_without_echo() {
        let files = template(NAME);
        let manifest: Value = serde_json::from_slice(&files["mod.json"]).unwrap();
        for (key, value) in [
            ("id", json!("mod.local.other")),
            ("entry", json!("../index.tsx")),
            ("files", json!(["private"])),
            ("build", json!(1)),
            ("capabilities", json!({"host": HOST, "clipboard": true})),
            ("capabilities", json!({"host": ["v1.theme.get", "*"]})),
            (
                "capabilities",
                json!({"host": ["v1.agent.send", "v1.theme.get"]}),
            ),
            (
                "capabilities",
                json!({"host": ["v1.theme.get", "v1.theme.get"]}),
            ),
            ("capabilities", json!([HOST])),
        ] {
            let mut bad = manifest.clone();
            bad[key] = value;
            assert!(validate_manifest(NAME, &serde_json::to_vec(&bad).unwrap()).is_err());
        }
        let duplicate = manifest
            .to_string()
            .replacen('{', r#"{"entry":"private","#, 1);
        let error = validate_manifest(NAME, duplicate.as_bytes()).unwrap_err();
        assert!(!format!("{error:#}").contains("private"));
    }

    #[test]
    fn derived_layout_attaches_draft_to_workspace_side_panel_slot() {
        let doc = main_layout();
        let mut effective = doc.clone();
        effective.title = "临时标题".into();
        let derived = derive_layout(&doc, &effective, NAME, SLOT).unwrap();
        assert_eq!(derived.name, "main-session-stats");
        assert_eq!(derived.find_node_hidden(SLOT), Some(false));
        let Some(LayoutNode::PanelSlot { profiles, .. }) = derived.find_panel_slot(SLOT) else {
            panic!("expected workspace-side panel_slot");
        };
        let def = &profiles["default"];
        assert!(def.default_open);
        assert_eq!(def.default_panel.as_deref(), Some(NAME));
        assert_eq!(def.panels[0].mod_name, NAME);
        assert_eq!(doc.find_node_hidden(SLOT), Some(true));
        for name in ["main", "navigator", "app-root", SLOT] {
            assert!(derive_layout(&doc, &doc, name, SLOT).is_err());
        }
        assert!(derive_layout(&doc, &doc, NAME, "navigator").is_err());
    }

    #[test]
    fn reject_occupied_or_ambiguous_targets_and_hidden_ancestors() {
        let doc = main_layout();
        for (pointer, replacement) in [
            ("/name", json!("other")),
            ("/root/children/0/content/mod", json!(NAME)),
            ("/root/children/0/id", json!(SLOT)),
            ("/root/hidden", json!(true)),
            ("/root/children/1/children/2/size", json!(0)),
            (
                "/options",
                json!({"hide": {"kind":"switch", "label":"隐藏", "set":{SLOT:{"hidden":true}}}}),
            ),
            (
                "/options",
                json!({"mode": {"kind":"choice", "label":"模式", "values":["a"], "default":"a", "set":{"a":{"app-root":{"hidden":true}}}}}),
            ),
        ] {
            let mut changed = json!(&doc);
            *changed.pointer_mut(pointer).unwrap() = replacement;
            let changed = serde_json::from_value(changed).unwrap();
            assert!(
                derive_layout(&doc, &changed, NAME, SLOT).is_err(),
                "{pointer}"
            );
            assert!(
                derive_layout(&changed, &doc, NAME, SLOT).is_err(),
                "{pointer}"
            );
        }
    }

    #[test]
    fn stack_must_select_the_target_branch_in_both_layouts() {
        let mut doc = json!(main_layout());
        doc["root"]["type"] = json!("stack");
        doc["root"]["active"] = json!("workspace");
        let authored: LayoutDocument = serde_json::from_value(doc.clone()).unwrap();
        derive_layout(&authored, &authored, NAME, SLOT).unwrap();
        for active in ["navigator", "missing"] {
            doc["root"]["active"] = json!(active);
            let effective = serde_json::from_value(doc.clone()).unwrap();
            assert!(derive_layout(&authored, &effective, NAME, SLOT).is_err());
            assert!(derive_layout(&effective, &authored, NAME, SLOT).is_err());
        }
    }

    #[test]
    fn capability_tier_and_generalized_block_derivation_enforce_safety_bounds() {
        assert_eq!(
            classify_host_capability("v1.theme.get"),
            CapabilityTier::Tier0SafeRead
        );
        assert_eq!(
            classify_host_capability("v1.terminal.list"),
            CapabilityTier::Tier1BusinessRead
        );
        assert_eq!(
            classify_host_capability("v1.agent.send"),
            CapabilityTier::Tier2WriteExec
        );
        assert_eq!(classify_host_capability("*"), CapabilityTier::Denied);

        let manifest = json!({
            "id": "mod.local.git-bar",
            "name": "git-bar",
            "version": "0.2.0",
            "entry": "index.tsx",
            "capabilities": { "host": ["v1.theme.get", "v1.projects.list"] }
        });
        assert!(
            validate_manifest_with_tier(
                "git-bar",
                &serde_json::to_vec(&manifest).unwrap(),
                CapabilityTier::Tier0SafeRead
            )
            .is_ok()
        );
        let write_manifest = json!({
            "id": "mod.local.git-bar",
            "name": "git-bar",
            "version": "0.2.0",
            "entry": "index.tsx",
            "capabilities": { "host": ["v1.agent.send"] }
        });
        assert!(
            validate_manifest_with_tier(
                "git-bar",
                &serde_json::to_vec(&write_manifest).unwrap(),
                CapabilityTier::Tier0SafeRead
            )
            .is_err()
        );

        let doc = main_layout();
        // 替换已有槽位时，默认拒绝，显式允许才返回 replaced_existing=true
        assert!(derive_layout_for_block(&doc, &doc, "git-bar", "navigator", false).is_err());
        let (derived, replaced) =
            derive_layout_for_block(&doc, &doc, "git-bar", "navigator", true).unwrap();
        assert!(replaced);
        assert_eq!(derived.name, "main-git-bar");
    }
}
