//! 顶层 40px 融合顶栏视图模型（`TopChromeViewModel`）与三段视口断点裁决器。
//!
//! Desktop (`renderer.rs`) 与 Web (`assets/web/index.html`) 直接消费同一套视图模型，
//! 确保双端在宽窄合并阈值、Details/Side 抽屉断点互斥、折叠态后台圆点与铺满态上零漂移。

use crate::layout::LayoutDocument;
use crate::workspace::{
    DEFAULT_SIDE_SLOT_ID, DETAILS_BLOCK_ID, DrawerKind, PanelMetadata, WorkspaceState,
};
use serde::{Deserialize, Serialize};

pub const TOP_CHROME_HEIGHT: f32 = 40.0;
pub const BREAKPOINT_WIDE_PX: f32 = 1360.0;
pub const BREAKPOINT_NARROW_PX: f32 = 960.0;
pub const HEADER_TAB_MERGE_MIN_WIDTH: f32 = 340.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TopChromeViewModel {
    pub sidebar_width: f32,
    pub side_width: f32,
    pub details_width: f32,
    pub viewport_width: f32,
    pub chrome_inset_left: f32,
    pub chrome_inset_right: f32,
    pub merge_side_tabs_in_header: bool,
    pub sidebar_hidden: bool,
    pub details_open: bool,
    pub side_open: bool,
    pub side_overlay: bool,
    pub expanded: bool,
    pub can_expand: bool,
    /// `"none"` | `"working"` | `"waiting"`
    pub nav_dot: String,
    /// `"chat"` | `"code"` | `"ewe"`
    pub mode: String,
    /// 进入 Studio (`"ewe"`) 前最后所在的普通模式（`"chat"` | `"code"`）
    pub previous_mode: String,
    pub active_surface: String,
    pub active_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_conversation_id: Option<String>,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub panels: Vec<PanelMetadata>,
    pub open_tabs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_panel_id: Option<String>,
    pub is_dark: bool,
    pub theme_name: String,
}

#[derive(Debug, Clone, Copy)]
pub struct DrawerResolution {
    pub details_open: bool,
    pub side_open: bool,
    pub side_overlay: bool,
    pub expanded: bool,
}

/// 根据视口宽度断点与当前主 Surface 裁决 Details 与 workspace-side 的最终显隐与覆盖状态：
/// - 非 `pane-chat` 主视图：两侧抽屉均收起且退出 `expanded`
/// - `viewport_width >= 1360`：Details 与 workspace-side 可并存
/// - `960 <= viewport_width < 1360`：Details 与 workspace-side 自动互斥（保留最近打开者）
/// - `viewport_width < 960`：进入覆盖模式（同时仍保持二者互斥）
pub fn resolve_drawers(
    raw_details_open: bool,
    raw_side_open: bool,
    raw_expanded: bool,
    last_opened: DrawerKind,
    active_surface: &str,
    viewport_width: f32,
) -> DrawerResolution {
    if active_surface != "pane-chat" {
        return DrawerResolution {
            details_open: false,
            side_open: false,
            side_overlay: viewport_width < BREAKPOINT_NARROW_PX,
            expanded: false,
        };
    }

    let side_overlay = viewport_width < BREAKPOINT_NARROW_PX;
    let mut details_open = raw_details_open;
    let mut side_open = raw_side_open;

    if viewport_width < BREAKPOINT_WIDE_PX && details_open && side_open {
        match last_opened {
            DrawerKind::Side => details_open = false,
            DrawerKind::Details => side_open = false,
        }
    }

    // 铺满模式下 Details 让位
    let expanded = raw_expanded && side_open;
    if expanded {
        details_open = false;
    }

    DrawerResolution {
        details_open,
        side_open,
        side_overlay,
        expanded,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_top_chrome(
    authored: &LayoutDocument,
    pre_slot_layout: &LayoutDocument,
    workspace: &WorkspaceState,
    active_surface: &str,
    viewport_width_override: Option<f32>,
    chrome_inset_left_override: Option<f32>,
    chrome_inset_right_override: Option<f32>,
    is_dark: bool,
    theme_name: String,
) -> TopChromeViewModel {
    let viewport_width = viewport_width_override
        .filter(|w| w.is_finite() && *w > 0.0)
        .unwrap_or(workspace.context.viewport_width)
        .max(320.0);
    let chrome_inset_left = chrome_inset_left_override.unwrap_or(workspace.context.chrome_inset_left);
    let chrome_inset_right =
        chrome_inset_right_override.unwrap_or(workspace.context.chrome_inset_right);

    let sidebar_hidden = pre_slot_layout
        .find_node_hidden("navigator")
        .unwrap_or(false);
    let sidebar_width = if sidebar_hidden {
        0.0
    } else {
        pre_slot_layout
            .find_node_size_px("navigator")
            .unwrap_or(264.0)
    };
    let side_width = pre_slot_layout
        .find_node_size_px(DEFAULT_SIDE_SLOT_ID)
        .unwrap_or(400.0);
    let details_width = pre_slot_layout
        .find_node_size_px(DETAILS_BLOCK_ID)
        .unwrap_or(260.0);

    let raw_side_open = workspace.raw_side_open(authored, DEFAULT_SIDE_SLOT_ID);
    let raw_details_open = workspace.raw_details_open();

    // 先检查是否具备可铺满的激活 Panel
    let prelim_panels = workspace.panels_snapshot(
        authored,
        DEFAULT_SIDE_SLOT_ID,
        active_surface,
        Some(raw_side_open),
    );
    let drawers = resolve_drawers(
        raw_details_open,
        raw_side_open,
        workspace.expanded && prelim_panels.can_expand,
        workspace.last_opened_drawer,
        active_surface,
        viewport_width,
    );

    let panels_snap = workspace.panels_snapshot(
        authored,
        DEFAULT_SIDE_SLOT_ID,
        active_surface,
        Some(drawers.side_open),
    );

    let merge_side_tabs_in_header = drawers.side_open
        && (drawers.expanded
            || (!drawers.side_overlay
                && (side_width - chrome_inset_right >= HEADER_TAB_MERGE_MIN_WIDTH)));

    let active_title = match active_surface {
        "pane-review" => "Inbox".to_string(),
        "pane-tasks" => "Tasks".to_string(),
        "pane-library" => "Library".to_string(),
        "pane-system" => "System".to_string(),
        _ => {
            if workspace.context.active_title.trim().is_empty() {
                "ewe".to_string()
            } else {
                workspace.context.active_title.clone()
            }
        }
    };

    TopChromeViewModel {
        sidebar_width,
        side_width,
        details_width,
        viewport_width,
        chrome_inset_left,
        chrome_inset_right,
        merge_side_tabs_in_header,
        sidebar_hidden,
        details_open: drawers.details_open,
        side_open: drawers.side_open,
        side_overlay: drawers.side_overlay,
        expanded: drawers.expanded,
        can_expand: panels_snap.can_expand,
        nav_dot: workspace.context.nav_dot.clone(),
        mode: workspace.mode().to_string(),
        previous_mode: workspace.previous_regular_mode().to_string(),
        active_surface: active_surface.to_string(),
        active_title,
        active_conversation_id: workspace.context.active_conversation_id.clone(),
        can_go_back: workspace.can_go_back(),
        can_go_forward: workspace.can_go_forward(),
        panels: panels_snap.panels,
        open_tabs: panels_snap.open_tabs,
        active_panel_id: panels_snap.active_panel_id,
        is_dark,
        theme_name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawer_breakpoints_handle_coexist_mutex_and_overlay() {
        // >= 1360: coexist
        let wide = resolve_drawers(true, true, false, DrawerKind::Side, "pane-chat", 1440.0);
        assert!(wide.details_open && wide.side_open && !wide.side_overlay);

        // 960..1360: mutex keeps last opened
        let mid_side = resolve_drawers(true, true, false, DrawerKind::Side, "pane-chat", 1200.0);
        assert!(!mid_side.details_open && mid_side.side_open && !mid_side.side_overlay);

        let mid_det = resolve_drawers(true, true, false, DrawerKind::Details, "pane-chat", 1200.0);
        assert!(mid_det.details_open && !mid_det.side_open && !mid_det.side_overlay);

        // < 960: overlay + mutex
        let narrow = resolve_drawers(true, true, false, DrawerKind::Side, "pane-chat", 800.0);
        assert!(!narrow.details_open && narrow.side_open && narrow.side_overlay);

        // non-chat surface hides both
        let review = resolve_drawers(true, true, true, DrawerKind::Side, "pane-review", 1440.0);
        assert!(!review.details_open && !review.side_open && !review.expanded);
    }
}
