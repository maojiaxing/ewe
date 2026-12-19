//! NSH 原生声明式布局递归渲染器与桌面壳层 `Root` 组件（仅桌面端使用）：
//! - 将 `ewe-shell` 的生效 `LayoutDocument`、悬浮层与 `active_frame_screen` 映射为 `nsh_core::AnyElement`；
//! - 提供 `build_host_root` 构造响应式 `nsh_core::element::Root`，监听 `ewe.shell.refresh` 仅在结构变更时重排布局；
//! - 自动绑定 `keys.json` 全局快捷键与 `Escape` 关闭当前 Frame Screen。

use crate::context::PlatformContext;
use crate::desktop::mod_registry::DesktopModRegistry;
use ewe_core::host::{CommandInvocation, host_methods};
use ewe_shell::{
    engine::ShellEngine,
    layout::{
        BlockContent, FloatingBlock, LayoutDocument, LayoutNode, NodeSize, PaneFrame, node_id,
    },
    theme::ResolvedTheme,
};
use nsh_core::element::{Root, desktop as nsh_desktop};
use nsh_core::prelude::*;
use serde_json::json;
use std::cell::RefCell;
use std::sync::{Arc, RwLock};
use tokio::runtime::Handle;

/// 桌面宿主 `HostChannel` 用于通知壳层 Root 检查布局/主题/弹窗变更的事件名。
pub const HOST_REFRESH_EVENT: &str = "ewe.shell.refresh";

struct HostShellState {
    ctx: PlatformContext,
    mods: Arc<DesktopModRegistry>,
    tokio_handle: Handle,
    devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
}

static HOST_SHELL_STATE: RwLock<Option<Arc<HostShellState>>> = RwLock::new(None);

/// 校验桌面预览审阅弹窗 URL：仅允许本机 loopback `/__dev/preview.html?ticket=<48位十六进制>`。
fn is_valid_loopback_preview_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let Some((port_str, tail)) = rest.split_once("/__dev/preview.html?ticket=") else {
        return false;
    };
    let Ok(port) = port_str.parse::<u16>() else {
        return false;
    };
    port > 0
        && tail.len() == 48
        && tail
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 构造桌面端原生主窗口的响应式 `Root` 组件（`devtools` 开启时同步支持 D1 预览审阅弹窗）。
pub fn build_host_root(
    ctx: PlatformContext,
    mods: Arc<DesktopModRegistry>,
    tokio_handle: Handle,
    devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
) -> Root {
    *HOST_SHELL_STATE.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(HostShellState {
        ctx,
        mods,
        tokio_handle,
        devtools,
    }));
    Root::new::<HostShellComponent>(|| ()).app_id("dev.ewe.desktop")
}

struct HostShellComponent;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LayoutSignature {
    layout_name: String,
    theme_name: String,
    is_dark: bool,
    focused_pane_id: Option<String>,
    active_frame_screen: Option<String>,
    effective_layout_json: String,
    mods_revision: u64,
}

fn capture_signature(shell: &ShellEngine, mods_revision: u64) -> LayoutSignature {
    let theme = shell.resolve_theme();
    let effective = shell.effective_layout();
    let effective_layout_json = serde_json::to_string(&effective).unwrap_or_default();
    LayoutSignature {
        layout_name: shell.active_layout_name.clone(),
        theme_name: theme.name,
        is_dark: theme.is_dark,
        focused_pane_id: shell.focused_pane_id.clone(),
        active_frame_screen: shell.active_frame_screen.clone(),
        effective_layout_json,
        mods_revision,
    }
}

fn appearance_for(is_dark: bool) -> Appearance {
    if is_dark {
        Appearance::Dark
    } else {
        Appearance::Light
    }
}

fn bind_global_key(chord: &str, cmd: CommandInvocation, ctx: PlatformContext, rt: Handle) {
    let is_apple = apple_keys();
    let parsed = match nsh_core::keymap::Keystroke::parse_with(chord, is_apple) {
        Ok(k) => k,
        Err(err) => {
            log::warn!("[desktop-keys] 忽略无效快捷键 `{chord}`: {err}");
            return;
        }
    };
    if let Some(why) = parsed.reserved(os()) {
        log::warn!("[desktop-keys] 跳过系统保留快捷键 `{chord}`: {why}");
        return;
    }
    let opts = KeyOptions {
        scope: KeyScope::App,
        when: nsh_core::keymap::When::Always,
        ..KeyOptions::default()
    };
    on_key_with(chord, opts, move |_| {
        let registry = Arc::clone(&ctx.registry);
        let payload = json!(cmd);
        rt.spawn(async move {
            if let Err(err) = registry.call(host_methods::COMMAND_RUN, payload).await {
                log::warn!("[desktop-keys] 执行快捷键命令失败: {err}");
            }
        });
    });
}

impl Component for HostShellComponent {
    type Props = ();
    type Event = NoEvent;

    fn view(_props: Self::Props, _cx: Scope<Self::Event>) -> impl IntoElement {
        let Some(state) = HOST_SHELL_STATE
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        else {
            return view()
                .size_full()
                .items_center()
                .justify_center()
                .child(text("ewe host state not initialized"))
                .into_element();
        };

        let (initial_sig, initial_title) = {
            let guard = state.ctx.shell.lock().unwrap();
            let raw_title = guard.active_layout().title.trim().to_string();
            let title = if raw_title.is_empty() {
                "ewe".to_string()
            } else {
                raw_title
            };
            (capture_signature(&guard, state.mods.revision()), title)
        };
        set_color_scheme(appearance_for(initial_sig.is_dark));
        nsh_desktop::set_quit_mode(nsh_core::desktop::QuitMode::LastWindowClosed);

        // 绑定 keys.json 全局快捷键
        let global_keys: Vec<(String, CommandInvocation)> = {
            let guard = state.ctx.shell.lock().unwrap();
            guard
                .keys
                .global
                .iter()
                .map(|(chord, target)| (chord.clone(), target.into_invocation()))
                .collect()
        };
        for (chord, cmd) in global_keys {
            bind_global_key(&chord, cmd, state.ctx.clone(), state.tokio_handle.clone());
        }

        // Escape 关闭当前打开的 Frame Screen 浮层（Search / Palette / Settings）
        {
            let ctx = state.ctx.clone();
            let rt = state.tokio_handle.clone();
            let opts = KeyOptions {
                scope: KeyScope::App,
                when: nsh_core::keymap::When::Always,
                pass_through: true,
                ..KeyOptions::default()
            };
            on_key_with("escape", opts, move |_| {
                let has_frame = ctx.shell.lock().unwrap().active_frame_screen.is_some();
                if !has_frame {
                    return;
                }
                let registry = Arc::clone(&ctx.registry);
                let payload = json!(CommandInvocation {
                    name: "frame.close".to_string(),
                    args: json!({}),
                });
                rt.spawn(async move {
                    if let Err(err) = registry.call(host_methods::COMMAND_RUN, payload).await {
                        log::warn!("[desktop-keys] frame.close 失败: {err}");
                    }
                });
            });
        }

        let version = signal(0u64);
        let title_sig = signal(initial_title);
        let open = signal(true);
        let last_sig = RefCell::new(initial_sig);

        // D1：可选桌面内嵌 WebView 实时预览弹窗状态（WKWebView / WebView2，仅人工审阅，不承载自动化）
        let initial_review = state
            .devtools
            .as_ref()
            .and_then(|d| d.desktop_review_window())
            .filter(|w| is_valid_loopback_preview_url(&w.url));
        let review_open = signal(initial_review.is_some());
        let review_title = signal(
            initial_review
                .as_ref()
                .map(|w| w.title.clone())
                .unwrap_or_else(|| "Mod Preview".to_string()),
        );
        let review_url = signal(
            initial_review
                .as_ref()
                .map(|w| w.url.clone())
                .unwrap_or_default(),
        );
        let last_review_seq = RefCell::new(initial_review.map(|w| w.open_seq));

        nsh_desktop::on_reopen(move || {
            open.set(true);
        });

        // 仅在布局、主题、焦点分屏、Frame Screen 或预览审阅弹窗发生变化时更新对应信号，
        // 避免高频流式消息增量导致 Mod 槽位反复卸载/重挂。
        {
            let ctx = state.ctx.clone();
            let mods = Arc::clone(&state.mods);
            let devtools = state.devtools.clone();
            on_host_event(HOST_REFRESH_EVENT, move |_| {
                let (next_sig, next_title) = {
                    let guard = ctx.shell.lock().unwrap();
                    let raw_title = guard.active_layout().title.trim().to_string();
                    let title = if raw_title.is_empty() {
                        "ewe".to_string()
                    } else {
                        raw_title
                    };
                    (capture_signature(&guard, mods.revision()), title)
                };
                if title_sig.get_untracked() != next_title {
                    title_sig.set(next_title);
                }
                let mut prev = last_sig.borrow_mut();
                if *prev != next_sig {
                    if prev.is_dark != next_sig.is_dark {
                        set_color_scheme(appearance_for(next_sig.is_dark));
                    }
                    *prev = next_sig;
                    version.set(version.get_untracked().wrapping_add(1));
                }
                if let Some(dev) = &devtools {
                    let next_review = dev
                        .desktop_review_window()
                        .filter(|w| is_valid_loopback_preview_url(&w.url));
                    let next_seq = next_review.as_ref().map(|w| w.open_seq);
                    let mut prev_seq = last_review_seq.borrow_mut();
                    if *prev_seq != next_seq {
                        *prev_seq = next_seq;
                        match next_review {
                            Some(win) => {
                                review_title.set(win.title);
                                review_url.set(win.url);
                                review_open.set(true);
                            }
                            None => {
                                review_open.set(false);
                                review_url.set(String::new());
                            }
                        }
                    }
                }
            });
        }

        let shell = Arc::clone(&state.ctx.shell);
        let mods = Arc::clone(&state.mods);
        let main_window = nsh_desktop::window()
            .id("main")
            .title(title_sig)
            .default_size(size(px(1280.0), px(820.0)))
            .restore_bounds(true)
            .open(open)
            .on_open_change(move |ev| {
                open.set(ev.open);
            })
            .content(move || {
                let shell = Arc::clone(&shell);
                let mods = Arc::clone(&mods);
                view().size_full().child(dynamic(move || {
                    let _ = version.get();
                    let (doc, theme, focused, frame) = {
                        let guard = shell.lock().unwrap();
                        (
                            guard.effective_layout(),
                            guard.resolve_theme(),
                            guard.focused_pane_id.clone(),
                            guard.active_frame_screen.clone(),
                        )
                    };
                    render_layout(&doc, &theme, focused.as_deref(), frame.as_deref(), &mods)
                }))
            });

        let Some(devtools_for_popup) = state.devtools.clone() else {
            return main_window.into_element();
        };

        let preview_window =
            nsh_desktop::window()
                .id("dev-preview")
                .title(review_title)
                .default_size(size(px(460.0), px(640.0)))
                .open(review_open)
                .on_open_change(move |ev| {
                    review_open.set(ev.open);
                    if !ev.open {
                        devtools_for_popup.close_desktop_review_window();
                    }
                })
                .content(move || {
                    view()
                    .size_full()
                    .flex_col()
                    .child(
                        view()
                            .h(px(28.0))
                            .px(px(10.0))
                            .items_center()
                            .bg(rgb(0x1e2028))
                            .child(
                                text("Isolated Mod Preview (Read-only Review · No Production Data)")
                                    .text_size(px(11.0))
                                    .text_color(rgb(0xc8cdd8)),
                            ),
                    )
                    .child(
                        view()
                            .flex_1()
                            .min_h(px(0.0))
                            .child(web_view(review_url).size_full()),
                    )
                });

        view()
            .child(main_window)
            .child(preview_window)
            .into_element()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParentAxis {
    Row,
    Column,
}

/// 将 `#rgb` / `#rrggbb` / `#rrggbbaa` 十六进制颜色解析为 `Rgba`。
pub fn parse_hex_color(raw: &str) -> Option<Rgba> {
    let hex = raw.trim().strip_prefix('#')?;
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some(rgb(((r as u32) << 16) | ((g as u32) << 8) | (b as u32)))
        }
        6 => {
            let val = u32::from_str_radix(hex, 16).ok()?;
            Some(rgb(val))
        }
        8 => {
            let val = u32::from_str_radix(hex, 16).ok()?;
            Some(rgba(val))
        }
        _ => None,
    }
}

fn apply_bg<E: Styled>(el: E, token: &str, theme: &ResolvedTheme) -> E {
    let hex = theme.tokens.resolve_color(token);
    if let Some(c) = parse_hex_color(&hex) {
        el.bg(c)
    } else {
        el
    }
}

pub fn render_layout(
    doc: &LayoutDocument,
    theme: &ResolvedTheme,
    focused_pane_id: Option<&str>,
    active_frame_screen: Option<&str>,
    mods: &DesktopModRegistry,
) -> AnyElement {
    let mut root = apply_bg(view().relative().size_full(), "background", theme).child(render_node(
        &doc.root,
        theme,
        ParentAxis::Column,
        None,
        focused_pane_id,
        true,
        mods,
    ));

    for fl in &doc.floating {
        root = root.child(render_floating(fl, theme, mods));
    }

    if let Some(screen) = active_frame_screen {
        let frame_key = format!("frame/{screen}");
        let (card_w, card_h) = match screen {
            "settings" => (900.0, 640.0),
            "devtools" => (960.0, 660.0),
            _ => (640.0, 480.0),
        };
        let mut card = apply_bg(
            view()
                .w(px(card_w))
                .h(px(card_h))
                .rounded(px(12.0))
                .border_1()
                .overflow_hidden(),
            "popover",
            theme,
        );
        if let Some(border_col) = parse_hex_color(&theme.tokens.border) {
            card = card.border_color(border_col);
        }
        card = card.child(
            native("host.mod_slot")
                .size_full()
                .prop("instanceId", json!(format!("frame:{screen}")))
                .prop("propsJson", json!("{}"))
                .prop("isFrameScreen", json!(true))
                .prop("themeName", json!(theme.name))
                .prop("modBuild", json!(mods.build_number(&frame_key)))
                .prop("modName", json!(frame_key)),
        );

        let backdrop = view()
            .absolute()
            .inset(px(0.0))
            .z_index(50)
            .flex_col()
            .items_center()
            .justify_center()
            .bg(rgba(0x00000059))
            .child(card);

        root = root.child(backdrop);
    }

    root.into_element()
}

fn render_node(
    node: &LayoutNode,
    theme: &ResolvedTheme,
    parent_axis: ParentAxis,
    parent_pane_frame: Option<&PaneFrame>,
    focused_pane_id: Option<&str>,
    is_root: bool,
    mods: &DesktopModRegistry,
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
            if is_root {
                el = el.flex_1().size_full();
            } else {
                if let Some(s) = size.and_then(|v| v.as_px()) {
                    el = match parent_axis {
                        ParentAxis::Row => el.w(px(s)),
                        ParentAxis::Column => el.h(px(s)),
                    };
                }
                if flex.is_some() || size.and_then(|v| v.as_weight()).is_some() {
                    el = el.flex_1();
                }
            }
            let effective_gap = pane.as_ref().map(|p| p.gap).or(*gap);
            if let Some(g) = effective_gap {
                el = el.gap(px(g));
            }
            if let Some(p) = padding {
                el = el.p(px(*p));
            }
            if let Some(bg) = background {
                el = apply_bg(el, bg, theme);
            }
            let child_pf = pane.as_ref().or(parent_pane_frame);
            for child in children {
                el = el.child(render_node(
                    child,
                    theme,
                    ParentAxis::Row,
                    child_pf,
                    focused_pane_id,
                    false,
                    mods,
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
            if is_root {
                el = el.flex_1().size_full();
            } else {
                if let Some(s) = size.and_then(|v| v.as_px()) {
                    el = match parent_axis {
                        ParentAxis::Row => el.w(px(s)),
                        ParentAxis::Column => el.h(px(s)),
                    };
                }
                if flex.is_some() || size.and_then(|v| v.as_weight()).is_some() {
                    el = el.flex_1();
                }
            }
            let effective_gap = pane.as_ref().map(|p| p.gap).or(*gap);
            if let Some(g) = effective_gap {
                el = el.gap(px(g));
            }
            if let Some(p) = padding {
                el = el.p(px(*p));
            }
            if let Some(bg) = background {
                el = apply_bg(el, bg, theme);
            }
            let child_pf = pane.as_ref().or(parent_pane_frame);
            for child in children {
                el = el.child(render_node(
                    child,
                    theme,
                    ParentAxis::Column,
                    child_pf,
                    focused_pane_id,
                    false,
                    mods,
                ));
            }
            el.into_element()
        }
        LayoutNode::Stack {
            size,
            flex,
            background,
            hidden,
            active,
            children,
            ..
        } => {
            if *hidden {
                return view().into_element();
            }
            let mut el = view().flex_col();
            if is_root {
                el = el.flex_1().size_full();
            } else {
                if let Some(s) = size.and_then(|v| v.as_px()) {
                    el = match parent_axis {
                        ParentAxis::Row => el.w(px(s)),
                        ParentAxis::Column => el.h(px(s)),
                    };
                }
                if flex.is_some() || size.and_then(|v| v.as_weight()).is_some() {
                    el = el.flex_1();
                }
            }
            if let Some(bg) = background {
                el = apply_bg(el, bg, theme);
            }
            if let Some(active_child) = children.iter().find(|c| node_id(c) == active) {
                el = el.child(render_node(
                    active_child,
                    theme,
                    ParentAxis::Column,
                    parent_pane_frame,
                    focused_pane_id,
                    false,
                    mods,
                ));
            }
            el.into_element()
        }
        LayoutNode::Block {
            id,
            size,
            flex,
            padding,
            background,
            hidden,
            content,
            ..
        } => {
            if *hidden {
                return view().into_element();
            }
            let mut slot = match content {
                BlockContent::Mod { mod_name, props } => native("host.mod_slot")
                    .prop("instanceId", json!(id))
                    .prop("propsJson", json!(props.to_string()))
                    .prop("themeName", json!(theme.name))
                    .prop("modBuild", json!(mods.build_number(mod_name)))
                    .prop("modName", json!(mod_name)),
                BlockContent::Tab { tab, pane } => native("host.tab_pane_host")
                    .prop("instanceId", json!(id))
                    .prop("tab", json!(tab))
                    .prop("paneRadius", json!(pane.radius))
                    .prop("paneVeil", json!(pane.veil))
                    .prop("themeName", json!(theme.name)),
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
                    .prop("paneFocused", json!(is_focused))
                    .prop("paneBorderColor", json!(border_color))
                    .prop("paneRadius", json!(pf.radius))
                    .prop("paneVeil", json!(if is_focused { 0.0 } else { pf.veil }));
                if pf.radius > 0.0 {
                    slot = slot.rounded(px(pf.radius)).overflow_hidden();
                }
                if let Some(c) = parse_hex_color(&border_color) {
                    slot = slot.border_1().border_color(c);
                }
            }

            if let Some(bg) = background {
                slot = apply_bg(slot, bg, theme);
            }
            if let Some(p) = padding {
                slot = slot.p(px(*p));
            }
            if is_root {
                slot = slot.flex_1().size_full();
            } else {
                if let Some(NodeSize::PxObj { px: s } | NodeSize::PxNumber(s)) = size {
                    slot = match parent_axis {
                        ParentAxis::Row => slot.w(px(*s)),
                        ParentAxis::Column => slot.h(px(*s)),
                    };
                }
                if flex.is_some() || size.and_then(|v| v.as_weight()).is_some() {
                    slot = slot.flex_1();
                }
            }
            slot.into_element()
        }
    }
}

fn render_floating(
    fl: &FloatingBlock,
    theme: &ResolvedTheme,
    mods: &DesktopModRegistry,
) -> AnyElement {
    let (mod_name, props_json) = match &fl.content {
        BlockContent::Mod { mod_name, props } => (mod_name.clone(), props.to_string()),
        BlockContent::Tab { tab, .. } => (format!("tab:{tab}"), "{}".to_string()),
    };
    let mut slot = native("host.mod_slot")
        .absolute()
        .z_index(20)
        .w(px(320.0))
        .h(px(420.0))
        .rounded(px(10.0))
        .overflow_hidden()
        .prop("instanceId", json!(fl.id))
        .prop("propsJson", json!(props_json))
        .prop("floatingEdge", json!(fl.edge))
        .prop("floatingAlign", json!(fl.align))
        .prop("floatingPeek", json!(fl.peek.unwrap_or(0.0)))
        .prop("themeName", json!(theme.name))
        .prop("modBuild", json!(mods.build_number(&mod_name)))
        .prop("modName", json!(mod_name));

    slot = match fl.edge.as_str() {
        "left" => slot.left(px(12.0)).top(px(12.0)),
        "right" => slot.right(px(12.0)).top(px(12.0)),
        "top" => slot.top(px(12.0)).left(px(12.0)),
        _ => slot.bottom(px(12.0)).right(px(12.0)),
    };

    slot.into_element()
}

#[cfg(test)]
mod tests {
    use super::is_valid_loopback_preview_url;

    #[test]
    fn preview_popup_url_allows_only_loopback_ticket_route() {
        let ticket = "0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(is_valid_loopback_preview_url(&format!(
            "http://127.0.0.1:8080/__dev/preview.html?ticket={ticket}"
        )));
        assert!(!is_valid_loopback_preview_url(&format!(
            "https://127.0.0.1:8080/__dev/preview.html?ticket={ticket}"
        )));
        assert!(!is_valid_loopback_preview_url(&format!(
            "http://example.com:8080/__dev/preview.html?ticket={ticket}"
        )));
        assert!(!is_valid_loopback_preview_url(
            "http://127.0.0.1:8080/__dev/preview.html?ticket=short"
        ));
        assert!(!is_valid_loopback_preview_url(&format!(
            "http://127.0.0.1:8080/api/state?ticket={ticket}"
        )));
        assert!(!is_valid_loopback_preview_url(&format!(
            "http://127.0.0.1:0/__dev/preview.html?ticket={ticket}"
        )));
    }
}
