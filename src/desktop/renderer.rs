//! NSH 原生声明式布局递归渲染器（仅桌面端使用）：
//! 将 `ewe-shell` 的生效 `LayoutDocument`、悬浮层与 `active_frame_screen` 映射为 `nsh_core::AnyElement`。

use ewe_shell::{
    layout::{BlockContent, FloatingBlock, LayoutDocument, LayoutNode, NodeSize, PaneFrame, node_id},
    theme::ResolvedTheme,
};
use nsh_core::prelude::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParentAxis {
    Row,
    Column,
}

pub fn render_layout(
    doc: &LayoutDocument,
    theme: &ResolvedTheme,
    focused_pane_id: Option<&str>,
    active_frame_screen: Option<&str>,
) -> AnyElement {
    let mut root = view()
        .relative()
        .size_full()
        .child(render_node(
            &doc.root,
            theme,
            ParentAxis::Column,
            None,
            focused_pane_id,
        ));

    for fl in &doc.floating {
        root = root.child(render_floating(fl, theme));
    }

    if let Some(screen) = active_frame_screen {
        root = root.child(
            native("host.mod_slot")
                .prop("instanceId", format!("frame:{screen}"))
                .prop("modName", format!("frame/{screen}"))
                .prop("isFrameScreen", "true")
                .prop("themeName", theme.name.clone()),
        );
    }

    root.into_element()
}

fn render_node(
    node: &LayoutNode,
    theme: &ResolvedTheme,
    parent_axis: ParentAxis,
    parent_pane_frame: Option<&PaneFrame>,
    focused_pane_id: Option<&str>,
) -> AnyElement {
    match node {
        LayoutNode::Row {
            size,
            flex,
            gap,
            padding,
            background,
            pane,
            hidden,
            children,
            ..
        } => {
            if *hidden {
                return view().into_element();
            }
            let mut el = view().flex_row();
            if let Some(s) = size.and_then(|v| v.as_px()) {
                el = match parent_axis {
                    ParentAxis::Row => el.w(px(s)),
                    ParentAxis::Column => el.h(px(s)),
                };
            }
            if flex.is_some() || size.and_then(|v| v.as_weight()).is_some() {
                el = el.flex_1();
            }
            let effective_gap = pane.as_ref().map(|p| p.gap).or(*gap);
            if let Some(g) = effective_gap {
                el = el.gap(px(g));
            }
            if let Some(p) = padding {
                el = el.p(px(*p));
            }
            if let Some(bg) = background {
                let _resolved_hex = theme.tokens.resolve_color(bg);
            }
            let child_pf = pane.as_ref().or(parent_pane_frame);
            for child in children {
                el = el.child(render_node(
                    child,
                    theme,
                    ParentAxis::Row,
                    child_pf,
                    focused_pane_id,
                ));
            }
            el.into_element()
        }
        LayoutNode::Column {
            size,
            flex,
            gap,
            padding,
            background,
            pane,
            hidden,
            children,
            ..
        } => {
            if *hidden {
                return view().into_element();
            }
            let mut el = view().flex_col();
            if let Some(s) = size.and_then(|v| v.as_px()) {
                el = match parent_axis {
                    ParentAxis::Row => el.w(px(s)),
                    ParentAxis::Column => el.h(px(s)),
                };
            }
            if flex.is_some() || size.and_then(|v| v.as_weight()).is_some() {
                el = el.flex_1();
            }
            let effective_gap = pane.as_ref().map(|p| p.gap).or(*gap);
            if let Some(g) = effective_gap {
                el = el.gap(px(g));
            }
            if let Some(p) = padding {
                el = el.p(px(*p));
            }
            if let Some(bg) = background {
                let _resolved_hex = theme.tokens.resolve_color(bg);
            }
            let child_pf = pane.as_ref().or(parent_pane_frame);
            for child in children {
                el = el.child(render_node(
                    child,
                    theme,
                    ParentAxis::Column,
                    child_pf,
                    focused_pane_id,
                ));
            }
            el.into_element()
        }
        LayoutNode::Stack {
            size,
            flex,
            hidden,
            active,
            children,
            ..
        } => {
            if *hidden {
                return view().into_element();
            }
            let mut el = view().flex_col();
            if let Some(s) = size.and_then(|v| v.as_px()) {
                el = match parent_axis {
                    ParentAxis::Row => el.w(px(s)),
                    ParentAxis::Column => el.h(px(s)),
                };
            }
            if flex.is_some() || size.and_then(|v| v.as_weight()).is_some() {
                el = el.flex_1();
            }
            if let Some(active_child) = children.iter().find(|c| node_id(c) == active) {
                el = el.child(render_node(
                    active_child,
                    theme,
                    ParentAxis::Column,
                    parent_pane_frame,
                    focused_pane_id,
                ));
            }
            el.into_element()
        }
        LayoutNode::Block {
            id,
            size,
            flex,
            hidden,
            content,
            ..
        } => {
            if *hidden {
                return view().into_element();
            }
            let mut slot = match content {
                BlockContent::Mod { mod_name, props } => native("host.mod_slot")
                    .prop("instanceId", id.clone())
                    .prop("modName", mod_name.clone())
                    .prop("propsJson", props.to_string())
                    .prop("themeName", theme.name.clone()),
                BlockContent::Tab { tab, pane } => native("host.tab_pane_host")
                    .prop("instanceId", id.clone())
                    .prop("tab", tab.clone())
                    .prop("paneRadius", pane.radius.to_string())
                    .prop("paneVeil", pane.veil.to_string())
                    .prop("themeName", theme.name.clone()),
            };

            if let Some(pf) = parent_pane_frame {
                let is_focused = focused_pane_id == Some(id.as_str());
                let border_color = if is_focused {
                    pf.focus
                        .as_ref()
                        .map(|b| theme.tokens.resolve_color(&b.color))
                        .unwrap_or_else(|| theme.tokens.accent.clone())
                } else {
                    pf.border
                        .as_ref()
                        .map(|b| theme.tokens.resolve_color(&b.color))
                        .unwrap_or_else(|| theme.tokens.border.clone())
                };
                slot = slot
                    .prop("paneFocused", is_focused.to_string())
                    .prop("paneBorderColor", border_color)
                    .prop("paneRadius", pf.radius.to_string())
                    .prop(
                        "paneVeil",
                        if is_focused {
                            "0".into()
                        } else {
                            pf.veil.to_string()
                        },
                    );
            }

            if let Some(NodeSize::PxObj { px: s } | NodeSize::PxNumber(s)) = size {
                slot = match parent_axis {
                    ParentAxis::Row => slot.w(px(*s)),
                    ParentAxis::Column => slot.h(px(*s)),
                };
            }
            if flex.is_some() || size.and_then(|v| v.as_weight()).is_some() {
                slot = slot.flex_1();
            }
            slot.into_element()
        }
    }
}

fn render_floating(fl: &FloatingBlock, theme: &ResolvedTheme) -> AnyElement {
    let (mod_name, props_json) = match &fl.content {
        BlockContent::Mod { mod_name, props } => (mod_name.clone(), props.to_string()),
        BlockContent::Tab { tab, .. } => (format!("tab:{tab}"), "{}".to_string()),
    };
    native("host.mod_slot")
        .prop("instanceId", fl.id.clone())
        .prop("modName", mod_name)
        .prop("propsJson", props_json)
        .prop("floatingEdge", fl.edge.clone())
        .prop("floatingAlign", fl.align.clone())
        .prop("floatingPeek", fl.peek.unwrap_or(0.0).to_string())
        .prop("themeName", theme.name.clone())
        .into_element()
}
