//! NSH 原生声明式布局递归渲染器与桌面壳层 `Root` 组件（仅桌面端使用）：
//! - 将 `ewe-shell` 的生效 `LayoutDocument`、悬浮层与 `active_frame_screen` 映射为 `nsh_core::AnyElement`；
//! - 提供 `build_host_root` 构造响应式 `nsh_core::element::Root`，监听 `ewe.shell.refresh` 仅在结构变更时重排布局；
//! - 自动绑定 `keys.json` 全局快捷键与 `Escape` 关闭当前 Frame Screen。

use crate::context::PlatformContext;
use crate::desktop::mod_registry::DesktopModRegistry;
use ewe_core::host::{CommandInvocation, host_methods};
use ewe_shell::{
    chrome::{TOP_CHROME_HEIGHT, TopChromeViewModel},
    engine::ShellEngine,
    layout::{
        BlockContent, FloatingBlock, LayoutDocument, LayoutNode, NodeSize, PaneFrame, node_id,
    },
    theme::ResolvedTheme,
    workspace::DEFAULT_SIDE_SLOT_ID,
};
use nsh_core::desktop::{
    MenuRole, TitleBarControls, TitleBarOptions, TitleBarStyle, WindowAttributes,
};
use nsh_core::element::{
    Root,
    desktop::{self as nsh_desktop, MenuItem, popup_menu_at},
};
use nsh_core::prelude::*;
use serde_json::json;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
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
struct PendingPairItem {
    code: String,
    view_id: String,
    block_id: String,
    scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingActivationItem {
    code: String,
    mod_key: String,
    layout_name: String,
    declared_caps: String,
    runtime_data_scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UntrustedProjectItem {
    root: PathBuf,
    digest: String,
    summary_items: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveAgentGrantItem {
    session_id: String,
    block_id: String,
    scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct TrustedApprovalSnapshot {
    pending_pair: Option<PendingPairItem>,
    pending_activation: Option<PendingActivationItem>,
    untrusted_projects: Vec<UntrustedProjectItem>,
    active_agent_grant: Option<ActiveAgentGrantItem>,
}

impl TrustedApprovalSnapshot {
    fn is_empty(&self) -> bool {
        self.pending_pair.is_none()
            && self.pending_activation.is_none()
            && self.untrusted_projects.is_empty()
            && self.active_agent_grant.is_none()
    }
}

fn capture_trusted_approvals(
    ctx: &PlatformContext,
    devtools: Option<&ewe_devtools::SharedDevTools>,
) -> TrustedApprovalSnapshot {
    let mut snap = TrustedApprovalSnapshot::default();
    if let Some(dev) = devtools {
        let payload = dev.pending_approvals_for_host_shell();
        if let Some(p) = payload.get("pendingPair").filter(|v| v.is_object())
            && let Some(code) = p["code"].as_str()
        {
            snap.pending_pair = Some(PendingPairItem {
                code: code.to_string(),
                view_id: p["viewId"].as_str().unwrap_or_default().to_string(),
                block_id: p["blockId"].as_str().unwrap_or_default().to_string(),
                scope: p["scope"].as_str().unwrap_or_default().to_string(),
            });
        }
        if let Some(a) = payload.get("pendingActivation").filter(|v| v.is_object())
            && let Some(code) = a["code"].as_str()
        {
            snap.pending_activation = Some(PendingActivationItem {
                code: code.to_string(),
                mod_key: a["modKey"].as_str().unwrap_or_default().to_string(),
                layout_name: a["layoutName"].as_str().unwrap_or_default().to_string(),
                declared_caps: serde_json::to_string(&a["declaredCaps"])
                    .unwrap_or_else(|_| "{}".to_string()),
                runtime_data_scope: a["runtimeDataScope"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            });
        }
        let agents = ctx.agents.lock().unwrap();
        let active_id = agents.active_conversation_id().to_string();
        if let Some(grant) = agents.dev_session_context(&active_id) {
            snap.active_agent_grant = Some(ActiveAgentGrantItem {
                session_id: active_id,
                block_id: grant.block_id.clone(),
                scope: grant.scope.clone(),
            });
        }
    }

    for proj in ctx.trust.lock().unwrap().pending_untrusted() {
        let mut items = proj.bot_files.clone();
        for m in &proj.mod_dirs {
            let caps = proj
                .mod_capabilities
                .get(m)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if caps.is_empty() {
                items.push(format!(".ewe/mods/{m}"));
            } else {
                items.push(format!(".ewe/mods/{m} [{}]", caps.join(", ")));
            }
        }
        snap.untrusted_projects.push(UntrustedProjectItem {
            root: proj.root,
            digest: proj.digest,
            summary_items: items.join(", "),
        });
    }
    snap
}

fn approve_untrusted_project(
    ctx: &PlatformContext,
    mods: &Arc<DesktopModRegistry>,
    rt: &Handle,
    root: &Path,
    digest: &str,
) {
    let caps = vec!["bots".to_string(), "mods".to_string()];
    let rec = match ctx.trust.lock().unwrap().approve(root, digest, caps) {
        Ok(rec) => rec,
        Err(err) => {
            log::warn!("[desktop-trust] 批准工作区信任失败: {err}");
            return;
        }
    };
    {
        let mut bots = ctx.bots.lock().unwrap();
        bots.load_dir(&rec.root.join(".agents/bots"), "workspace");
        bots.sync_snapshot(&mut ctx.snapshots.lock().unwrap());
        ctx.agents.lock().unwrap().sync_bot_policies(&bots);
    }
    let mods_dir = rec.root.join(".ewe/mods");
    if mods_dir.is_dir() {
        mods.add_extra_mod_root(mods_dir);
        let mods_bg = Arc::clone(mods);
        let ctx_bg = ctx.clone();
        rt.spawn(async move {
            if let Err(err) = mods_bg.build_all().await {
                log::warn!("[desktop-trust] 构建已信任项目 Mod 失败: {err}");
            }
            ctx_bg.notify_state_changed();
        });
    }
    ctx.notify_state_changed();
}

fn approval_button(label: &str, primary: bool, on_press: impl Fn() + 'static) -> AnyElement {
    let base = view()
        .px(px(10.0))
        .py(px(4.0))
        .rounded(px(7.0))
        .border_1()
        .on_press(on_press);
    let styled = if primary {
        base.bg(rgb(0xd97757)).border_color(rgb(0xd97757)).child(
            text(label.to_string())
                .text_size(px(12.0))
                .text_color(rgb(0xffffff)),
        )
    } else {
        base.bg(rgb(0x2a2a27)).border_color(rgb(0x3a3a36)).child(
            text(label.to_string())
                .text_size(px(12.0))
                .text_color(rgb(0xf0efec)),
        )
    };
    styled.into_element()
}

fn approval_row(summary: String, actions: Vec<AnyElement>) -> AnyElement {
    let mut btn_row = view().flex_row().items_center().gap(px(6.0));
    for btn in actions {
        btn_row = btn_row.child(btn);
    }
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            text(summary)
                .text_size(px(12.0))
                .text_color(rgb(0xf0efec)),
        )
        .child(btn_row)
        .into_element()
}

fn render_trusted_approval_bar(
    snap: &TrustedApprovalSnapshot,
    state: &Arc<HostShellState>,
) -> AnyElement {
    if snap.is_empty() {
        return view().into_element();
    }

    let mut card = view()
        .flex_col()
        .gap(px(8.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(12.0))
        .bg(rgb(0x1e1e1c))
        .border_1()
        .border_color(rgb(0xd97757));

    if let (Some(p), Some(dev)) = (&snap.pending_pair, state.devtools.as_ref()) {
        let dev_allow = Arc::clone(dev);
        let code_allow = p.code.clone();
        let dev_deny = Arc::clone(dev);
        let code_deny = p.code.clone();
        card = card.child(approval_row(
            format!(
                "DevTools 配对请求 ({})：目标 {} / {}，范围 {}",
                p.code, p.view_id, p.block_id, p.scope
            ),
            vec![
                approval_button("允许", true, move || {
                    dev_allow.decide_pair_from_host(&code_allow, true);
                }),
                approval_button("拒绝", false, move || {
                    dev_deny.decide_pair_from_host(&code_deny, false);
                }),
            ],
        ));
    }

    if let (Some(a), Some(dev)) = (&snap.pending_activation, state.devtools.as_ref()) {
        let dev_allow = Arc::clone(dev);
        let code_allow = a.code.clone();
        let rt_allow = state.tokio_handle.clone();
        let dev_deny = Arc::clone(dev);
        let code_deny = a.code.clone();
        card = card.child(approval_row(
            format!(
                "正式启用提案 ({})：Mod {} → 布局 {} · 权限 {} · 数据范围：{}",
                a.code, a.mod_key, a.layout_name, a.declared_caps, a.runtime_data_scope
            ),
            vec![
                approval_button("确认启用", true, move || {
                    let dev = Arc::clone(&dev_allow);
                    let code = code_allow.clone();
                    rt_allow.spawn(async move {
                        if let Err(err) = dev.confirm_activation_from_host(&code).await {
                            log::warn!("[desktop-approval] 正式启用确认失败: {err}");
                        }
                    });
                }),
                approval_button("拒绝", false, move || {
                    dev_deny.reject_activation_from_host(&code_deny);
                }),
            ],
        ));
    }

    for proj in &snap.untrusted_projects {
        let ctx = state.ctx.clone();
        let mods = Arc::clone(&state.mods);
        let rt = state.tokio_handle.clone();
        let root = proj.root.clone();
        let digest = proj.digest.clone();
        card = card.child(approval_row(
            format!(
                "未信任工作区扩展：{}（{}）",
                proj.root.display(),
                proj.summary_items
            ),
            vec![approval_button("信任并加载", true, move || {
                approve_untrusted_project(&ctx, &mods, &rt, &root, &digest);
            })],
        ));
    }

    if let (Some(g), Some(dev)) = (&snap.active_agent_grant, state.devtools.as_ref()) {
        let dev_revoke = Arc::clone(dev);
        let session_id = g.session_id.clone();
        card = card.child(approval_row(
            format!(
                "当前会话 {} 已授权 DevTools MCP（槽位 {} · 范围 {}）",
                g.session_id, g.block_id, g.scope
            ),
            vec![approval_button("撤销会话授权", false, move || {
                dev_revoke.revoke_agent_session_from_host(&session_id);
            })],
        ));
    }

    view()
        .absolute()
        .top(px(12.0))
        .left(px(0.0))
        .right(px(0.0))
        .z_index(110)
        .items_center()
        .child(card)
        .into_element()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LayoutSignature {
    layout_name: String,
    theme_name: String,
    is_dark: bool,
    focused_pane_id: Option<String>,
    active_frame_screen: Option<String>,
    effective_layout_json: String,
    chrome_json: String,
    mods_revision: u64,
}

fn capture_signature(shell: &ShellEngine, mods_revision: u64) -> LayoutSignature {
    let theme = shell.resolve_theme();
    let effective = shell.effective_layout();
    let chrome = shell.chrome_view_model();
    let effective_layout_json = serde_json::to_string(&effective).unwrap_or_default();
    let chrome_json = serde_json::to_string(&chrome).unwrap_or_default();
    LayoutSignature {
        layout_name: shell.active_layout_name.clone(),
        theme_name: theme.name,
        is_dark: theme.is_dark,
        focused_pane_id: shell.focused_pane_id.clone(),
        active_frame_screen: shell.active_frame_screen.clone(),
        effective_layout_json,
        chrome_json,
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

        // Escape 优先关闭 Frame Screen 浮层，其次退出 workspace-side 铺满态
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
                let (has_frame, is_expanded) = {
                    let sh = ctx.shell.lock().unwrap();
                    (
                        sh.active_frame_screen.is_some(),
                        sh.chrome_view_model().expanded,
                    )
                };
                let registry = Arc::clone(&ctx.registry);
                if has_frame {
                    let payload = json!(CommandInvocation {
                        name: "frame.close".to_string(),
                        args: json!({}),
                    });
                    rt.spawn(async move {
                        if let Err(err) = registry.call(host_methods::COMMAND_RUN, payload).await {
                            log::warn!("[desktop-keys] frame.close 失败: {err}");
                        }
                    });
                } else if is_expanded {
                    rt.spawn(async move {
                        if let Err(err) = registry
                            .call(
                                host_methods::WORKSPACE_PANEL_EXPAND,
                                json!({ "slot": DEFAULT_SIDE_SLOT_ID, "expanded": false }),
                            )
                            .await
                        {
                            log::warn!("[desktop-keys] 退出铺满态失败: {err}");
                        }
                    });
                }
            });
        }

        let version = signal(0u64);
        let initial_approvals =
            capture_trusted_approvals(&state.ctx, state.devtools.as_deref());
        let approvals_sig = signal(initial_approvals.clone());
        let last_approvals = RefCell::new(initial_approvals);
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
                let next_approvals = capture_trusted_approvals(&ctx, devtools.as_deref());
                let mut prev_approvals = last_approvals.borrow_mut();
                if *prev_approvals != next_approvals {
                    *prev_approvals = next_approvals.clone();
                    approvals_sig.set(next_approvals);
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
        let approval_state = Arc::clone(&state);
        let chrome_state = Arc::clone(&state);
        let mut title_bar_opts = TitleBarOptions::default();
        title_bar_opts.style = TitleBarStyle::Hidden;
        title_bar_opts.height = Some(px(TOP_CHROME_HEIGHT));
        title_bar_opts.controls = TitleBarControls::System;
        let mut win_attrs = WindowAttributes::default();
        win_attrs.title_bar = Some(title_bar_opts);

        let main_window = nsh_desktop::window()
            .id("main")
            .title(title_sig)
            .attributes(win_attrs)
            .default_size(size(px(1280.0), px(820.0)))
            .restore_bounds(true)
            .open(open)
            .on_open_change(move |ev| {
                open.set(ev.open);
            })
            .content(move || {
                let shell = Arc::clone(&shell);
                let mods = Arc::clone(&mods);
                let approval_state = Arc::clone(&approval_state);
                let chrome_state = Arc::clone(&chrome_state);
                view()
                    .relative()
                    .size_full()
                    .child(dynamic(move || {
                        let _ = version.get();
                        let (doc, theme, chrome, focused, frame) = {
                            let guard = shell.lock().unwrap();
                            (
                                guard.effective_layout(),
                                guard.resolve_theme(),
                                guard.chrome_view_model(),
                                guard.focused_pane_id.clone(),
                                guard.active_frame_screen.clone(),
                            )
                        };
                        render_layout_with_chrome(
                            &doc,
                            &theme,
                            &chrome,
                            focused.as_deref(),
                            frame.as_deref(),
                            &mods,
                            &chrome_state,
                        )
                    }))
                    .child(dynamic(move || {
                        let snap = approvals_sig.get();
                        render_trusted_approval_bar(&snap, &approval_state)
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

fn spawn_rpc(state: &Arc<HostShellState>, method: &'static str, payload: serde_json::Value) {
    let registry = Arc::clone(&state.ctx.registry);
    state.tokio_handle.spawn(async move {
        if let Err(err) = registry.call(method, payload).await {
            log::warn!("[desktop-chrome] RPC {method} 失败: {err}");
        }
    });
}

fn spawn_cmd(state: &Arc<HostShellState>, name: &'static str, args: serde_json::Value) {
    spawn_rpc(
        state,
        host_methods::COMMAND_RUN,
        json!({ "name": name, "args": args }),
    );
}

fn chrome_button(
    label: impl Into<String>,
    active: bool,
    disabled: bool,
    theme: &ResolvedTheme,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    let fg_hex = if active {
        &theme.tokens.foreground
    } else {
        &theme.tokens.muted
    };
    let mut btn = view()
        .h(px(26.0))
        .px(px(7.0))
        .rounded(px(6.0))
        .items_center()
        .justify_center();
    if active {
        btn = apply_bg(btn, "surface", theme);
    }
    if !disabled {
        btn = btn.on_press(on_press);
    }
    let mut lbl = text(label.into()).text_size(px(12.0));
    if let Some(c) = parse_hex_color(fg_hex) {
        lbl = lbl.text_color(c);
    }
    btn.child(lbl).into_element()
}

fn build_app_menu_items(chrome: &TopChromeViewModel, state: &Arc<HostShellState>) -> Vec<MenuItem> {
    let s_new = Arc::clone(state);
    let mode_new = chrome.mode.clone();
    let s_proj = Arc::clone(state);
    let s_settings = Arc::clone(state);
    let s_search = Arc::clone(state);
    let s_sidebar = Arc::clone(state);
    let s_details = Arc::clone(state);
    let s_side = Arc::clone(state);
    let s_expand = Arc::clone(state);
    let s_palette = Arc::clone(state);
    let s_theme = Arc::clone(state);
    let s_system = Arc::clone(state);
    let s_back = Arc::clone(state);
    let s_fwd = Arc::clone(state);
    let s_chat = Arc::clone(state);
    let s_studio = Arc::clone(state);
    let s_inbox = Arc::clone(state);
    let s_tasks = Arc::clone(state);

    vec![
        MenuItem::submenu(
            "File",
            vec![
                MenuItem::new("New Session")
                    .shortcut("mod+n")
                    .on_select(move || {
                        spawn_cmd(
                            &s_new,
                            "stack.select",
                            json!({ "stackId": "workspace-primary", "blockId": "pane-chat" }),
                        );
                        spawn_rpc(
                            &s_new,
                            host_methods::AGENT_ACTIVE_SET,
                            json!({ "scope": mode_new }),
                        );
                    }),
                MenuItem::new("New Project...").on_select(move || {
                    spawn_cmd(
                        &s_proj,
                        "frame.open",
                        json!({ "screen": "settings", "tab": "projects" }),
                    );
                }),
                MenuItem::separator(),
                MenuItem::new("Settings")
                    .shortcut("mod+,")
                    .on_select(move || {
                        spawn_cmd(&s_settings, "frame.open", json!({ "screen": "settings" }));
                    }),
                MenuItem::separator(),
                MenuItem::role(MenuRole::Quit),
            ],
        ),
        MenuItem::submenu(
            "Edit",
            vec![
                MenuItem::role(MenuRole::Cut),
                MenuItem::role(MenuRole::Copy),
                MenuItem::role(MenuRole::Paste),
                MenuItem::role(MenuRole::SelectAll),
                MenuItem::separator(),
                MenuItem::new("Search")
                    .shortcut("mod+k")
                    .on_select(move || {
                        spawn_cmd(&s_search, "frame.open", json!({ "screen": "search" }));
                    }),
            ],
        ),
        MenuItem::submenu(
            "View",
            vec![
                MenuItem::new("Toggle Sidebar")
                    .shortcut("mod+b")
                    .on_select(move || {
                        spawn_cmd(&s_sidebar, "layout.toggle", json!({ "id": "navigator" }));
                    }),
                MenuItem::new("Toggle Details")
                    .shortcut("mod+shift+d")
                    .on_select(move || {
                        spawn_rpc(&s_details, host_methods::WORKSPACE_DETAILS_TOGGLE, json!({}));
                    }),
                MenuItem::new("Toggle Side Panel")
                    .shortcut("mod+\\")
                    .on_select(move || {
                        spawn_cmd(
                            &s_side,
                            "workspace.panel.toggle",
                            json!({ "slot": DEFAULT_SIDE_SLOT_ID }),
                        );
                    }),
                MenuItem::new("Expand Side Panel")
                    .shortcut("mod+shift+enter")
                    .on_select(move || {
                        spawn_cmd(
                            &s_expand,
                            "workspace.panel.expand.toggle",
                            json!({ "slot": DEFAULT_SIDE_SLOT_ID }),
                        );
                    }),
                MenuItem::separator(),
                MenuItem::new("Command Palette")
                    .shortcut("mod+shift+p")
                    .on_select(move || {
                        spawn_cmd(&s_palette, "frame.open", json!({ "screen": "palette" }));
                    }),
                MenuItem::new("Toggle Theme").on_select(move || {
                    spawn_cmd(&s_theme, "theme.toggle", json!({}));
                }),
                MenuItem::new("System / DevTools").on_select(move || {
                    spawn_cmd(
                        &s_system,
                        "stack.select",
                        json!({ "stackId": "workspace-primary", "blockId": "pane-system" }),
                    );
                }),
            ],
        ),
        MenuItem::submenu(
            "Go",
            vec![
                MenuItem::new("Back")
                    .disabled(!chrome.can_go_back)
                    .on_select(move || {
                        spawn_rpc(
                            &s_back,
                            host_methods::WORKSPACE_HISTORY_GO,
                            json!({ "delta": -1 }),
                        );
                    }),
                MenuItem::new("Forward")
                    .disabled(!chrome.can_go_forward)
                    .on_select(move || {
                        spawn_rpc(
                            &s_fwd,
                            host_methods::WORKSPACE_HISTORY_GO,
                            json!({ "delta": 1 }),
                        );
                    }),
                MenuItem::separator(),
                MenuItem::new("Chat").on_select(move || {
                    spawn_rpc(
                        &s_chat,
                        host_methods::WORKSPACE_MODE_SET,
                        json!({ "mode": "chat" }),
                    );
                    spawn_cmd(
                        &s_chat,
                        "stack.select",
                        json!({ "stackId": "workspace-primary", "blockId": "pane-chat" }),
                    );
                }),
                MenuItem::new("Studio").on_select(move || {
                    spawn_rpc(
                        &s_studio,
                        host_methods::WORKSPACE_MODE_SET,
                        json!({ "mode": "studio" }),
                    );
                    spawn_cmd(
                        &s_studio,
                        "stack.select",
                        json!({ "stackId": "workspace-primary", "blockId": "pane-chat" }),
                    );
                }),
                MenuItem::new("Inbox").on_select(move || {
                    spawn_cmd(
                        &s_inbox,
                        "stack.select",
                        json!({ "stackId": "workspace-primary", "blockId": "pane-review" }),
                    );
                }),
                MenuItem::new("Tasks").on_select(move || {
                    spawn_cmd(
                        &s_tasks,
                        "stack.select",
                        json!({ "stackId": "workspace-primary", "blockId": "pane-tasks" }),
                    );
                }),
            ],
        ),
        MenuItem::submenu(
            "Window",
            vec![
                MenuItem::role(MenuRole::Minimize),
                MenuItem::role(MenuRole::Zoom),
                MenuItem::role(MenuRole::ToggleFullScreen),
            ],
        ),
    ]
}

fn render_panel_tab_bar(
    chrome: &TopChromeViewModel,
    theme: &ResolvedTheme,
    state: &Arc<HostShellState>,
    is_docked: bool,
) -> AnyElement {
    let mut row = view().flex_row().items_center().gap(px(4.0));
    if is_docked {
        row = apply_bg(row.h(px(36.0)).px(px(8.0)).justify_between(), "chrome", theme);
        if let Some(bc) = parse_hex_color(&theme.tokens.border) {
            row = row.border_b_1().border_color(bc);
        }
    }

    let mut tabs_row = view().flex_row().items_center().gap(px(2.0));
    for tab_id in &chrome.open_tabs {
        let title = chrome
            .panels
            .iter()
            .find(|p| p.id == *tab_id)
            .map(|p| p.title.clone())
            .unwrap_or_else(|| tab_id.clone());
        let is_active = chrome.active_panel_id.as_deref() == Some(tab_id.as_str());
        let st_open = Arc::clone(state);
        let pid_open = tab_id.clone();
        let st_close = Arc::clone(state);
        let pid_close = tab_id.clone();

        let mut tab_el = view()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .h(px(26.0))
            .px(px(8.0))
            .rounded(px(6.0))
            .on_press(move || {
                spawn_rpc(
                    &st_open,
                    host_methods::WORKSPACE_PANEL_OPEN,
                    json!({ "slot": DEFAULT_SIDE_SLOT_ID, "panelId": pid_open }),
                );
            });
        if is_active {
            tab_el = apply_bg(tab_el, "surface", theme);
        }
        let mut title_txt = text(title).text_size(px(11.5));
        if let Some(c) = parse_hex_color(if is_active {
            &theme.tokens.foreground
        } else {
            &theme.tokens.muted
        }) {
            title_txt = title_txt.text_color(c);
        }
        let close_btn = view().px(px(3.0)).on_press(move || {
            spawn_rpc(
                &st_close,
                host_methods::WORKSPACE_PANEL_CLOSE,
                json!({ "slot": DEFAULT_SIDE_SLOT_ID, "panelId": pid_close }),
            );
        });
        let close_lbl = text("×").text_size(px(11.0));
        tabs_row = tabs_row.child(tab_el.child(title_txt).child(close_btn.child(close_lbl)));
    }

    let mut actions = view().flex_row().items_center().gap(px(2.0));
    {
        let panels = chrome.panels.clone();
        let st_add = Arc::clone(state);
        actions = actions.child(chrome_button("+", false, false, theme, move || {
            let items: Vec<MenuItem> = panels
                .iter()
                .map(|p| {
                    let st = Arc::clone(&st_add);
                    let pid = p.id.clone();
                    MenuItem::new(p.title.clone()).on_select(move || {
                        spawn_rpc(
                            &st,
                            host_methods::WORKSPACE_PANEL_OPEN,
                            json!({ "slot": DEFAULT_SIDE_SLOT_ID, "panelId": pid }),
                        );
                    })
                })
                .collect();
            let _ = popup_menu_at(items, Point::new(px(900.0), px(40.0)));
        }));
    }

    if chrome.can_expand {
        let st_exp = Arc::clone(state);
        let next_exp = !chrome.expanded;
        let label = if chrome.expanded { "⤡" } else { "⤢" };
        actions = actions.child(chrome_button(label, chrome.expanded, false, theme, move || {
            spawn_rpc(
                &st_exp,
                host_methods::WORKSPACE_PANEL_EXPAND,
                json!({ "slot": DEFAULT_SIDE_SLOT_ID, "expanded": next_exp }),
            );
        }));
    }

    if is_docked {
        let st_close_all = Arc::clone(state);
        actions = actions.child(chrome_button("×", false, false, theme, move || {
            spawn_rpc(
                &st_close_all,
                host_methods::WORKSPACE_PANEL_CLOSE,
                json!({ "slot": DEFAULT_SIDE_SLOT_ID }),
            );
        }));
    }

    row.child(tabs_row).child(actions).into_element()
}

fn render_top_chrome(
    chrome: &TopChromeViewModel,
    theme: &ResolvedTheme,
    state: &Arc<HostShellState>,
) -> AnyElement {
    let is_chat = chrome.active_surface == "pane-chat";
    let mut bar = apply_bg(
        view()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(TOP_CHROME_HEIGHT))
            .pl(px(8.0 + chrome.chrome_inset_left))
            .pr(px(8.0 + chrome.chrome_inset_right))
            .gap(px(6.0)),
        "chrome",
        theme,
    );
    if let Some(bc) = parse_hex_color(&theme.tokens.border) {
        bar = bar.border_b_1().border_color(bc);
    }

    // 左端 WindowNavCluster（零跳动）+ [Chat | Studio]
    let st_menu = Arc::clone(state);
    let chrome_for_menu = chrome.clone();
    let menu_btn = chrome_button("☰", false, false, theme, move || {
        let items = build_app_menu_items(&chrome_for_menu, &st_menu);
        let _ = popup_menu_at(items, Point::new(px(12.0 + chrome_for_menu.chrome_inset_left), px(40.0)));
    });

    let st_nav = Arc::clone(state);
    let nav_label = if chrome.sidebar_hidden && chrome.nav_dot != "none" {
        "[│]•"
    } else {
        "[│]"
    };
    let nav_btn = chrome_button(nav_label, !chrome.sidebar_hidden, false, theme, move || {
        spawn_cmd(&st_nav, "layout.toggle", json!({ "id": "navigator" }));
    });

    let st_back = Arc::clone(state);
    let back_btn = chrome_button("<", false, !chrome.can_go_back, theme, move || {
        spawn_rpc(&st_back, host_methods::WORKSPACE_HISTORY_GO, json!({ "delta": -1 }));
    });
    let st_fwd = Arc::clone(state);
    let fwd_btn = chrome_button(">", false, !chrome.can_go_forward, theme, move || {
        spawn_rpc(&st_fwd, host_methods::WORKSPACE_HISTORY_GO, json!({ "delta": 1 }));
    });

    let st_chat = Arc::clone(state);
    let st_studio = Arc::clone(state);
    let mode_capsule = apply_bg(
        view()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .p(px(2.0))
            .rounded(px(7.0))
            .child(chrome_button(
                "Chat",
                chrome.mode != "studio",
                false,
                theme,
                move || {
                    spawn_rpc(
                        &st_chat,
                        host_methods::WORKSPACE_MODE_SET,
                        json!({ "mode": "chat" }),
                    );
                },
            ))
            .child(chrome_button(
                "Studio",
                chrome.mode == "studio",
                false,
                theme,
                move || {
                    spawn_rpc(
                        &st_studio,
                        host_methods::WORKSPACE_MODE_SET,
                        json!({ "mode": "studio" }),
                    );
                },
            )),
        "surface",
        theme,
    );

    let left_cluster = view()
        .flex_row()
        .items_center()
        .gap(px(3.0))
        .child(menu_btn)
        .child(nav_btn)
        .child(back_btn)
        .child(fwd_btn)
        .child(mode_capsule);

    // 中段标题 + ···
    let mut title_txt = text(chrome.active_title.clone()).text_size(px(12.5));
    if let Some(c) = parse_hex_color(&theme.tokens.foreground) {
        title_txt = title_txt.text_color(c);
    }
    let mut center_cluster = view()
        .flex_1()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .child(title_txt);
    if is_chat && let Some(cid) = chrome.active_conversation_id.clone() {
        let st_more = Arc::clone(state);
        center_cluster = center_cluster.child(chrome_button("···", false, false, theme, move || {
            let st_del = Arc::clone(&st_more);
            let cid_del = cid.clone();
            let st_det = Arc::clone(&st_more);
            let items = vec![
                MenuItem::new("Toggle Details").on_select(move || {
                    spawn_rpc(&st_det, host_methods::WORKSPACE_DETAILS_TOGGLE, json!({}));
                }),
                MenuItem::separator(),
                MenuItem::new("Delete Session").destructive(true).on_select(move || {
                    spawn_rpc(
                        &st_del,
                        host_methods::AGENT_DELETE,
                        json!({ "conversationId": cid_del }),
                    );
                }),
            ];
            let _ = popup_menu_at(items, Point::new(px(640.0), px(40.0)));
        }));
    }

    // 右段：[≡:] Details + 宽屏合并 PanelTabBar + [│] Side
    let mut right_cluster = view().flex_row().items_center().gap(px(4.0));
    if is_chat {
        let st_det = Arc::clone(state);
        right_cluster = right_cluster.child(chrome_button(
            "≡:",
            chrome.details_open,
            false,
            theme,
            move || {
                spawn_rpc(&st_det, host_methods::WORKSPACE_DETAILS_TOGGLE, json!({}));
            },
        ));
        if chrome.merge_side_tabs_in_header && chrome.side_open {
            right_cluster = right_cluster.child(render_panel_tab_bar(chrome, theme, state, false));
        }
        let st_side = Arc::clone(state);
        right_cluster = right_cluster.child(chrome_button(
            "[│]",
            chrome.side_open,
            false,
            theme,
            move || {
                spawn_cmd(
                    &st_side,
                    "workspace.panel.toggle",
                    json!({ "slot": DEFAULT_SIDE_SLOT_ID }),
                );
            },
        ));
    }

    bar.child(left_cluster)
        .child(center_cluster)
        .child(right_cluster)
        .into_element()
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
        None,
        None,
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
        root = root.child(render_frame_modal(screen, theme, mods));
    }

    root.into_element()
}

fn render_layout_with_chrome(
    doc: &LayoutDocument,
    theme: &ResolvedTheme,
    chrome: &TopChromeViewModel,
    focused_pane_id: Option<&str>,
    active_frame_screen: Option<&str>,
    mods: &DesktopModRegistry,
    state: &Arc<HostShellState>,
) -> AnyElement {
    let mut root = apply_bg(view().relative().flex_col().size_full(), "background", theme)
        .child(render_top_chrome(chrome, theme, state))
        .child(
            view().flex_1().min_h(px(0.0)).child(render_node(
                &doc.root,
                theme,
                Some(chrome),
                Some(state),
                ParentAxis::Column,
                None,
                focused_pane_id,
                true,
                mods,
            )),
        );

    for fl in &doc.floating {
        root = root.child(render_floating(fl, theme, mods));
    }

    if let Some(screen) = active_frame_screen {
        root = root.child(render_frame_modal(screen, theme, mods));
    }

    root.into_element()
}

fn render_frame_modal(
    screen: &str,
    theme: &ResolvedTheme,
    mods: &DesktopModRegistry,
) -> AnyElement {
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

    view()
        .absolute()
        .inset(px(0.0))
        .z_index(50)
        .flex_col()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000059))
        .child(card)
        .into_element()
}

#[allow(clippy::too_many_arguments)]
fn render_node(
    node: &LayoutNode,
    theme: &ResolvedTheme,
    chrome: Option<&TopChromeViewModel>,
    state: Option<&Arc<HostShellState>>,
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
                    chrome,
                    state,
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
                    chrome,
                    state,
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
            id,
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
            // 窄屏/非合并模式下，在 workspace-side 顶部下沉渲染 PanelTabBar（y = 40..76）
            if id == DEFAULT_SIDE_SLOT_ID
                && let (Some(ch), Some(st)) = (chrome, state)
                && ch.side_open
                && !ch.merge_side_tabs_in_header
            {
                el = el.child(render_panel_tab_bar(ch, theme, st, true));
            }
            if let Some(active_child) = children.iter().find(|c| node_id(c) == active) {
                el = el.child(render_node(
                    active_child,
                    theme,
                    chrome,
                    state,
                    ParentAxis::Column,
                    parent_pane_frame,
                    focused_pane_id,
                    false,
                    mods,
                ));
            }
            el.into_element()
        }
        LayoutNode::PanelSlot { .. } => view().into_element(),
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
    use super::{
        approve_untrusted_project, capture_trusted_approvals, is_valid_loopback_preview_url,
    };
    use crate::context::PlatformContext;
    use crate::desktop::mod_registry::DesktopModRegistry;
    use ewe_core::{
        agent::{AgentManager, DevSessionPromptContext},
        bot::BotStore,
        bridge::{BridgeMode, ConnectionSnapshot},
        copy_store::CopyCommandRouter,
        host::HostRegistry,
        project::ProjectStore,
        snapshot::LiveSnapshotStore,
        terminal::TerminalManager,
        trust::ProjectTrustStore,
    };
    use ewe_shell::{engine::ShellEngine, mods::signer::LocalSigner, paths::EwePaths};
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tokio::sync::broadcast;

    fn test_platform_ctx(root: &std::path::Path) -> (PlatformContext, Arc<DesktopModRegistry>) {
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../../defaults/layouts/main.json"),
        )
        .unwrap();
        let paths = EwePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            cache_dir: cache_dir.clone(),
        };
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(
                &config_dir,
                &state_dir,
                &defaults_dir.join("frame"),
                snapshots.clone(),
            )
            .unwrap(),
        ));
        let (state_tx, _) = broadcast::channel(16);
        let ctx = PlatformContext {
            shell,
            snapshots,
            command_router: Arc::new(Mutex::new(CopyCommandRouter::new())),
            projects: Arc::new(Mutex::new(ProjectStore::new())),
            bots: Arc::new(Mutex::new(BotStore::new())),
            trust: Arc::new(Mutex::new(ProjectTrustStore::load_or_new(
                state_dir.join("trusted_projects.json"),
            ))),
            terminals: Arc::new(Mutex::new(TerminalManager::new())),
            agents: Arc::new(Mutex::new(AgentManager::new())),
            connection: Arc::new(Mutex::new(ConnectionSnapshot {
                mode: BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: "standalone".into(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            })),
            agent_profiles: Arc::new(Mutex::new(json!({"items": []}))),
            registry: Arc::new(HostRegistry::new()),
            paths: paths.clone(),
            dev_defaults: false,
            config_dir,
            data_dir,
            state_dir,
            cache_dir,
            user_mods_dir: defaults_dir.join("mods"),
            user_frame_dir: defaults_dir.join("frame"),
            state_tx,
        };
        let signer = Arc::new(LocalSigner::load_or_init(&paths.signer_keys_dir()).unwrap());
        let mods = DesktopModRegistry::with_observations(
            ctx.user_mods_dir.clone(),
            ctx.user_frame_dir.clone(),
            paths.packages_cache_dir(),
            signer,
            None,
        );
        (ctx, mods)
    }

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

    #[tokio::test]
    async fn trusted_approval_bar_approves_untrusted_workspace_and_tracks_agent_grant() {
        let root = std::env::temp_dir().join(format!("ewe-desktop-trust-{}", ulid::Ulid::new()));
        let workspace = root.join("workspace");
        fs::create_dir_all(workspace.join(".agents/bots")).unwrap();
        fs::create_dir_all(workspace.join(".ewe/mods/sample-ext")).unwrap();
        fs::write(
            workspace.join(".agents/bots/helper.md"),
            "---\nname: Helper\ntag: helper\n---\nWorkspace helper",
        )
        .unwrap();
        fs::write(
            workspace.join(".ewe/mods/sample-ext/mod.json"),
            r#"{"id":"sample-ext","name":"Sample","capabilities":{"host":["v1.agent.active.get"]}}"#,
        )
        .unwrap();
        fs::write(
            workspace.join(".ewe/mods/sample-ext/index.tsx"),
            "import { mount, Text } from 'nsh'; mount(() => <Text>ok</Text>);",
        )
        .unwrap();

        let (ctx, mods) = test_platform_ctx(&root);
        let scan = ProjectTrustStore::scan_workspace(&workspace).unwrap();
        let digest = scan.digest.clone();
        ctx.trust.lock().unwrap().record_untrusted(scan);

        // 1. 未启用 devtools 时也必须展示未信任工作区扩展，且可一键批准加载 Bot 与 .ewe/mods
        let snap = capture_trusted_approvals(&ctx, None);
        assert_eq!(snap.untrusted_projects.len(), 1);
        assert!(
            snap.untrusted_projects[0]
                .summary_items
                .contains(".agents/bots/helper.md")
        );
        assert!(
            snap.untrusted_projects[0]
                .summary_items
                .contains(".ewe/mods/sample-ext [v1.agent.active.get]")
        );
        assert!(snap.active_agent_grant.is_none());

        let rt = tokio::runtime::Handle::current();
        approve_untrusted_project(&ctx, &mods, &rt, &workspace, &digest);
        assert!(capture_trusted_approvals(&ctx, None).is_empty());
        assert!(ctx.bots.lock().unwrap().resolve_tag("helper").is_some());
        assert!(
            ctx.trust
                .lock()
                .unwrap()
                .trusted_mod_roots()
                .iter()
                .any(|p| p.ends_with(".ewe/mods"))
        );

        // 2. 启用 DevTools 时同步展示当前会话的 MCP 授权（支持撤销）
        let shared = ewe_devtools::start_shared(ctx.dev_context(), "desktop", None).unwrap();
        let active_id = ctx.agents.lock().unwrap().active_conversation_id().to_string();
        ctx.agents.lock().unwrap().set_dev_session_context(
            &active_id,
            DevSessionPromptContext {
                instance_id: "inst-1".into(),
                view_id: "view-1".into(),
                block_id: "toolbox".into(),
                scope: "inspect,draft".into(),
                sdk_path: root.join("ewe.d.ts"),
                skill_path: root.join("SKILL.md"),
                handle_path: None,
            },
        );
        let snap_dev = capture_trusted_approvals(&ctx, Some(&shared));
        let grant = snap_dev
            .active_agent_grant
            .expect("should surface active agent grant in desktop approval bar");
        assert_eq!(grant.session_id, active_id);
        assert_eq!(grant.block_id, "toolbox");
        assert_eq!(grant.scope, "inspect,draft");

        let _ = fs::remove_dir_all(&root);
    }
}
