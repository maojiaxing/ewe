//! Single-tree workbench host layer: extension catalog, file watcher, host-bound instance
//! routing, and full business RPC dispatch (never forwarding pairing/activation/trust decisions).
use crate::context::PlatformContext;
use anyhow::{Context, Result, ensure};
use ewe_core::host::{host_events, host_methods};
use ewe_shell::{
    devtools::{Observations, Slot as ObsSlot, State as ObsState},
    gateway::{DevToolsPanelProvider, ModSessionGateway, WebEventCursor},
    layout::{BlockContent, LayoutDocument, LayoutNode, node_id},
    mods::{
        extensions::{
            AuthorizedExtension, ExtensionSnapshot, ExtensionSource, panel_catalog,
            select_extensions,
        },
        instances::{InstanceRoute, InstanceRouter},
    },
    watcher::{ConfigWatchMessage, start_config_watcher_messages},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

pub const PANELS: &[&str] = &[
    "activity",
    "conversation",
    "details",
    "library",
    "memory",
    "navigator",
    "review",
    "subagent-pane",
    "tasks",
    "toolbox",
];

pub const FRAMES: &[&str] = &[
    "devtools",
    "ewe-companion",
    "palette",
    "panel-launcher",
    "search",
    "settings",
];

pub const ALL_EXTENSIONS: &[&str] = &[
    "activity",
    "conversation",
    "details",
    "library",
    "memory",
    "navigator",
    "review",
    "subagent-pane",
    "tasks",
    "toolbox",
    "frame/devtools",
    "frame/ewe-companion",
    "frame/palette",
    "frame/panel-launcher",
    "frame/search",
    "frame/settings",
];

pub fn extension_id(key: &str) -> String {
    if let Some(name) = key.strip_prefix("frame/") {
        format!("frame.ewe.{name}")
    } else {
        format!("mod.local.{key}")
    }
}

#[cfg(feature = "desktop")]
pub fn key_from_extension_id(id: &str) -> Option<String> {
    if let Some(name) = id.strip_prefix("frame.ewe.") {
        Some(format!("frame/{name}"))
    } else {
        id.strip_prefix("mod.local.").map(str::to_owned)
    }
}

pub fn extension_dir(root: &Path, key: &str) -> PathBuf {
    if let Some(name) = key.strip_prefix("frame/") {
        root.join("frame").join(name)
    } else {
        root.join("extensions").join(key)
    }
}

#[cfg(test)]
pub fn builtin(root: &Path, key: &str) -> Result<AuthorizedExtension> {
    ensure!(
        ALL_EXTENSIONS.contains(&key),
        "不是单树内置扩展: {key}"
    );
    let (dir, source) = if let Some(name) = key.strip_prefix("frame/") {
        (root.join("frame").join(name), ExtensionSource::Frame)
    } else {
        (root.join("extensions").join(key), ExtensionSource::Builtin)
    };
    let snapshot = ExtensionSnapshot::read(&dir, source)?;
    let expected_id = extension_id(key);
    ensure!(
        snapshot.directory() == dir && snapshot.manifest().id == expected_id,
        "内置扩展来源或 ID 不匹配: {key}"
    );
    let baseline = snapshot.approval();
    snapshot.authorize(&[baseline])
}

/// Fixed shell App root: always loaded from shipped `defaults/app/` (never from user config).
pub fn app_source_dir(ctx: &PlatformContext) -> PathBuf {
    if ctx.dev_defaults {
        ctx.config_dir.join("app")
    } else {
        ctx.shipped_dir.join("app")
    }
}

fn scan_dir_snapshots(
    dir: &Path,
    source: ExtensionSource,
    out: &mut Vec<ExtensionSnapshot>,
    baseline_approvals: Option<&mut Vec<ewe_shell::mods::extensions::ExtensionApproval>>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();
    let mut baseline_approvals = baseline_approvals;
    for path in entries {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if !path.join("extension.json").is_file() {
            continue;
        }
        match ExtensionSnapshot::read(&path, source) {
            Ok(snap) => {
                if let Some(ref mut approvals) = baseline_approvals {
                    approvals.push(snap.approval());
                }
                out.push(snap);
            }
            Err(err) => {
                log::warn!(
                    "[workbench] 跳过无效扩展目录 {} ({source:?}): {err}",
                    path.display()
                );
            }
        }
    }
}

/// Resolves all currently authorized workbench extensions across Builtin, Frame, trusted
/// Project (`.ewe/extensions/`), and approved User (`$XDG_CONFIG_HOME/ewe/extensions/`) sources.
pub fn resolve_authorized_extensions(
    ctx: &PlatformContext,
) -> Result<BTreeMap<String, AuthorizedExtension>> {
    let mut candidates = Vec::new();
    let mut approvals = Vec::new();

    if ctx.dev_defaults {
        scan_dir_snapshots(
            &ctx.config_dir.join("extensions"),
            ExtensionSource::Builtin,
            &mut candidates,
            Some(&mut approvals),
        );
        scan_dir_snapshots(
            &ctx.config_dir.join("frame"),
            ExtensionSource::Frame,
            &mut candidates,
            Some(&mut approvals),
        );
        return select_extensions(candidates, &approvals);
    }

    // 1. Shipped builtin baseline + rebuilt frame baseline
    scan_dir_snapshots(
        &ctx.shipped_dir.join("extensions"),
        ExtensionSource::Builtin,
        &mut candidates,
        Some(&mut approvals),
    );
    let frame_dir = if ctx.user_frame_dir.is_dir() {
        ctx.user_frame_dir.clone()
    } else {
        ctx.shipped_dir.join("frame")
    };
    scan_dir_snapshots(
        &frame_dir,
        ExtensionSource::Frame,
        &mut candidates,
        Some(&mut approvals),
    );

    // 2. Trusted project extensions (`.ewe/extensions/*`, explicitly approved with `"extensions"`).
    for project_root in ctx.trust.lock().unwrap().trusted_extension_roots() {
        scan_dir_snapshots(
            &project_root,
            ExtensionSource::Project,
            &mut candidates,
            Some(&mut approvals),
        );
    }

    // 3. User extensions (`$XDG_CONFIG_HOME/ewe/extensions/*`):
    //    - Synced copies matching builtin digest are automatically skipped by `select_extensions`;
    //    - Custom/modified user extensions require an explicit record in `ExtensionApprovalStore`.
    let user_approvals = ctx.extension_approvals.lock().unwrap().approvals();
    approvals.extend(user_approvals);
    let mut user_candidates = Vec::new();
    scan_dir_snapshots(
        &ctx.user_extensions_dir,
        ExtensionSource::User,
        &mut user_candidates,
        None,
    );
    for cand in user_candidates {
        let matches_shipped = candidates.iter().any(|b| {
            b.source() == ExtensionSource::Builtin
                && b.key() == cand.key()
                && b.digest() == cand.digest()
        });
        if !matches_shipped && !approvals.contains(&cand.approval()) {
            log::info!(
                "[workbench] 用户扩展 `{}` ({}) 尚未获得完整业务权限批准，已跳过加载",
                cand.key(),
                cand.directory().display()
            );
        }
        candidates.push(cand);
    }

    select_extensions(candidates, &approvals)
}

pub fn resolve_single_extension(
    ctx: &PlatformContext,
    key: &str,
) -> Result<Option<AuthorizedExtension>> {
    let mut selected = resolve_authorized_extensions(ctx)?;
    Ok(selected.remove(key))
}

/// Syncs `WorkspaceState.panel_catalog` from the currently authorized extensions.
pub fn sync_panel_catalog_for_ctx(ctx: &PlatformContext) {
    if let Ok(selected) = resolve_authorized_extensions(ctx)
        && !selected.is_empty()
    {
        let catalog = panel_catalog(&selected);
        ctx.shell
            .lock()
            .unwrap()
            .workspace
            .set_panel_catalog(catalog);
    }
}

/// Syncs `WorkspaceState.panel_catalog` from the same built-in extension manifests that the
/// loader serves so titles, icons, shortcuts and `expandable` flags stay consistent.
#[cfg(test)]
pub fn sync_panel_catalog(ctx: &PlatformContext, root: &Path) {
    let mut selected = BTreeMap::new();
    for &key in PANELS {
        if let Ok(ext) = builtin(root, key) {
            selected.insert(key.to_owned(), ext);
        }
    }
    if !selected.is_empty() {
        let catalog = panel_catalog(&selected);
        ctx.shell
            .lock()
            .unwrap()
            .workspace
            .set_panel_catalog(catalog);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum WatchUpdate {
    App,
    Extension(String),
    Config(PathBuf),
}

/// Watches the active configuration root (`defaults/` in `--dev-defaults`, or user `config_dir`
/// in standard XDG mode). Emits dynamic `WatchUpdate::Extension(name)` for any directory under
/// `extensions/` (including newly activated user extensions), plus `frame/` & `app/` in dev mode.
pub fn watch_ctx(ctx: &PlatformContext) -> Result<(impl Sized + use<>, mpsc::Receiver<WatchUpdate>)> {
    let root = ctx.config_dir.clone();
    let watch_app_and_frame = ctx.dev_defaults;
    let (tx, rx) = std::sync::mpsc::channel();
    let guard = start_config_watcher_messages(&root, tx)?;
    let (send, updates) = mpsc::channel(64);
    std::thread::Builder::new()
        .name("ewe-tree-watch".into())
        .spawn(move || {
            while let Ok(ConfigWatchMessage::Changed(mut paths)) = rx.recv() {
                while let Ok(ConfigWatchMessage::Changed(more)) =
                    rx.recv_timeout(Duration::from_millis(100))
                {
                    paths.extend(more);
                }
                let mut changed = BTreeSet::new();
                let app_base = root.join("app");
                let ext_base = root.join("extensions");
                let frame_base = root.join("frame");
                let layouts_base = root.join("layouts");
                let themes_base = root.join("themes");
                let settings_file = root.join("settings.json");
                let keys_file = root.join("keys.json");

                for path in paths {
                    if watch_app_and_frame && path.starts_with(&app_base) {
                        changed.insert(WatchUpdate::App);
                    }
                    if let Ok(rel) = path.strip_prefix(&ext_base) {
                        if let Some(first) = rel.components().next() {
                            let name = first.as_os_str().to_string_lossy();
                            if !name.is_empty() && !name.starts_with('.') {
                                changed.insert(WatchUpdate::Extension(name.into_owned()));
                            }
                        } else {
                            for &key in PANELS {
                                changed.insert(WatchUpdate::Extension(key.into()));
                            }
                        }
                    }
                    if watch_app_and_frame
                        && let Ok(rel) = path.strip_prefix(&frame_base)
                    {
                        if let Some(first) = rel.components().next() {
                            let name = first.as_os_str().to_string_lossy();
                            if !name.is_empty() && !name.starts_with('.') {
                                changed.insert(WatchUpdate::Extension(format!("frame/{name}")));
                            }
                        } else {
                            for &name in FRAMES {
                                changed.insert(WatchUpdate::Extension(format!("frame/{name}")));
                            }
                        }
                    }
                    if path.starts_with(&layouts_base)
                        || path.starts_with(&themes_base)
                        || path == settings_file
                        || path == keys_file
                    {
                        changed.insert(WatchUpdate::Config(path));
                    }
                }
                for item in changed {
                    if send.blocking_send(item).is_err() {
                        return;
                    }
                }
            }
        })?;
    Ok((guard, updates))
}

#[cfg(test)]
pub fn watch(root: &Path) -> Result<(impl Sized + use<>, mpsc::Receiver<WatchUpdate>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let guard = start_config_watcher_messages(root, tx)?;
    let (send, updates) = mpsc::channel(32);
    let root = root.to_owned();
    std::thread::Builder::new()
        .name("ewe-tree-watch".into())
        .spawn(move || {
            while let Ok(ConfigWatchMessage::Changed(mut paths)) = rx.recv() {
                while let Ok(ConfigWatchMessage::Changed(more)) =
                    rx.recv_timeout(Duration::from_millis(100))
                {
                    paths.extend(more);
                }
                let mut changed = BTreeSet::new();
                let app_base = root.join("app");
                let ext_base = root.join("extensions");
                let frame_base = root.join("frame");
                let layouts_base = root.join("layouts");
                let themes_base = root.join("themes");
                let settings_file = root.join("settings.json");
                let keys_file = root.join("keys.json");

                for path in paths {
                    if path.starts_with(&app_base) {
                        changed.insert(WatchUpdate::App);
                    }
                    for &key in PANELS {
                        if path == ext_base || path.starts_with(ext_base.join(key)) {
                            changed.insert(WatchUpdate::Extension(key.into()));
                        }
                    }
                    for &name in FRAMES {
                        if path == frame_base || path.starts_with(frame_base.join(name)) {
                            changed.insert(WatchUpdate::Extension(format!("frame/{name}")));
                        }
                    }
                    if path.starts_with(&layouts_base)
                        || path.starts_with(&themes_base)
                        || path == settings_file
                        || path == keys_file
                    {
                        changed.insert(WatchUpdate::Config(path));
                    }
                }
                for item in changed {
                    if send.blocking_send(item).is_err() {
                        return;
                    }
                }
            }
        })?;
    Ok((guard, updates))
}

/// Complete business RPC allowlist for the workbench host.
/// Pairing, activation confirmation/rejection, and project trust decisions are NEVER listed here.
pub const METHODS: &[&str] = &[
    // Shell & layout
    host_methods::STATE_GET,
    host_methods::THEME_GET,
    host_methods::OPTIONS_GET,
    host_methods::SETTINGS_GET,
    host_methods::SETTINGS_SET,
    host_methods::KEYS_GET,
    host_methods::COMMAND_RUN,
    // Copy-scoped runtime
    host_methods::COMMAND_NEXT,
    host_methods::SNAPSHOT_READ,
    host_methods::STORAGE_GET,
    host_methods::STORAGE_SET,
    host_methods::STORAGE_REMOVE,
    // Projects & bots
    host_methods::PROJECTS_LIST,
    host_methods::PROJECTS_GET,
    host_methods::PROJECTS_UPSERT,
    host_methods::PROJECTS_DELETE,
    host_methods::BOTS_LIST,
    host_methods::BOTS_GET,
    host_methods::BOTS_RESOLVE_TAG,
    host_methods::BOTS_UPSERT,
    host_methods::BOTS_DELETE,
    // Agent & subagents
    host_methods::AGENT_SEND,
    host_methods::AGENT_STEER,
    host_methods::AGENT_CANCEL,
    host_methods::AGENT_APPROVE,
    host_methods::AGENT_HISTORY,
    host_methods::AGENT_ATTACHMENT_THUMBNAIL,
    host_methods::AGENT_ACTIVE_GET,
    host_methods::AGENT_ACTIVE_SET,
    host_methods::AGENT_UPDATE,
    host_methods::AGENT_DELETE,
    host_methods::AGENT_HANDOFF,
    host_methods::AGENT_HANDOFF_ROTATE,
    host_methods::AGENT_HANDOFF_READ,
    host_methods::AGENT_HANDOFF_RESUME,
    host_methods::AGENT_PROFILES_LIST,
    host_methods::AGENT_SUBAGENT_GET,
    host_methods::AGENT_SUBAGENT_CANCEL,
    host_methods::AGENT_SUBAGENT_APPROVE,
    host_methods::AGENT_SUBAGENT_PROMOTE,
    host_methods::ACTIVITY_LIST,
    // Workspace
    host_methods::WORKSPACE_MODE_GET,
    host_methods::WORKSPACE_MODE_SET,
    host_methods::WORKSPACE_DETAILS_SET,
    host_methods::WORKSPACE_DETAILS_TOGGLE,
    host_methods::WORKSPACE_PANELS_LIST,
    host_methods::WORKSPACE_PANEL_OPEN,
    host_methods::WORKSPACE_PANEL_EXPAND,
    host_methods::WORKSPACE_PANEL_CLOSE,
    host_methods::WORKSPACE_HISTORY_GO,
    // pixelEwe companion state & sanitized UI context
    host_methods::COMPANION_STATE_GET,
    host_methods::COMPANION_STATE_SET,
    host_methods::COMPANION_UI_CONTEXT_GET,
    // Terminals, git, connection, machines, fs
    host_methods::TERMINAL_LIST,
    host_methods::TERMINAL_RUN,
    host_methods::TERMINAL_KILL,
    host_methods::TERMINAL_ATTACH,
    host_methods::TERMINAL_INPUT,
    host_methods::TERMINAL_RESIZE,
    host_methods::TERMINAL_DETACH,
    host_methods::GIT_STATUS,
    host_methods::GIT_DIFF,
    host_methods::GIT_REVERT_FILE,
    host_methods::GIT_WORKTREE_CREATE,
    host_methods::GIT_WORKTREE_REMOVE,
    host_methods::FS_AGENTS_MD_GET,
    host_methods::FS_AGENTS_MD_SET,
    // Chat artifacts & library
    host_methods::ARTIFACTS_LIST,
    host_methods::ARTIFACTS_GET,
    host_methods::ARTIFACTS_UPSERT,
    host_methods::ARTIFACTS_DELETE,
    host_methods::CONNECTION_GET,
    host_methods::CONNECTION_WORKER_UPDATE,
    host_methods::CONNECTION_WORKER_STOP,
    host_methods::MACHINES_LIST,
    host_methods::FS_LIST_DIRS,
    // Tasks, memory, model families
    host_methods::TASK_CHECKPOINT_UPSERT,
    host_methods::TASK_CHECKPOINT_LIST,
    host_methods::TASK_CHECKPOINT_AUDIT,
    host_methods::TASK_CHECKPOINT_DISMISS,
    host_methods::MEMORY_INDEX,
    host_methods::MEMORY_GET,
    host_methods::MEMORY_MUTATE,
    host_methods::MEMORY_CANDIDATE_SAVE,
    host_methods::MEMORY_CANDIDATE_GET,
    host_methods::MEMORY_CANDIDATE_APPLY,
    host_methods::MEMORY_CANDIDATE_DISCARD,
    host_methods::MODEL_FAMILIES_LIST,
    host_methods::MODEL_FAMILIES_UPSERT,
    host_methods::MODEL_FAMILIES_RESET,
    host_methods::MODEL_FAMILIES_DELETE,
    // Slash commands & skills
    host_methods::COMMANDS_LIST,
    host_methods::SKILLS_LIST,
    host_methods::SKILLS_INSPECT,
    host_methods::SKILLS_SET_ENABLED,
    host_methods::SKILLS_SET_SCOPES,
    host_methods::SKILLS_SET_SETTINGS,
    host_methods::SKILLS_IMPORT,
    host_methods::SKILLS_DELETE,
    host_methods::SKILLS_HUB_SYNC,
    host_methods::SKILLS_HUB_PUBLISH,
    host_methods::SKILLS_HUB_REMOVE,
    // Cloud/hub bridge primitives
    host_methods::CLOUD_RPC,
    host_methods::CLOUD_STREAM_SEND,
    host_methods::CLOUD_EVENTS_POLL,
    host_methods::HUB_RPC,
    host_methods::HUB_STREAM_SEND,
    host_methods::HUB_EVENTS_POLL,
    // Read-only DevTools panel overview & slot telemetry
    "v1.devtools.panel.get",
    "v1.devtools.slot.report",
    "v1.tree.error",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlotReport {
    pub block_id: String,
    pub ext_key: String,
    #[serde(default)]
    pub load_id: u64,
    #[serde(default)]
    pub revision: String,
    pub phase: String,
    #[serde(default)]
    pub visible: bool,
    #[serde(default)]
    pub error: Option<String>,
}

pub type SlotReportHook = Arc<dyn Fn(&str, &SlotReport) + Send + Sync>;

/// 将单树扩展的 `v1.devtools.slot.report` 桥接到 `ewe-shell` 的 `Observations`，
/// 以 `(viewId, blockId, loadId, revision)` 关联加载、激活、可见、挂载、恢复与错误。
pub fn make_slot_report_hook(obs: Arc<Mutex<Observations>>) -> SlotReportHook {
    Arc::new(move |view_id: &str, report: &SlotReport| {
        let mut guard = obs.lock().unwrap();
        if !guard.connected(view_id) {
            return;
        }
        let load_id = report.load_id.max(1);
        let obs_rev = if report.revision.is_empty() {
            None
        } else {
            let rev = guard.source(&report.ext_key, &report.revision);
            guard.built(&report.ext_key, &rev, "0.1.0");
            Some(rev)
        };
        match report.phase.as_str() {
            "loading" | "activating" => {
                guard.receive(
                    view_id,
                    ObsSlot::new(
                        view_id.to_owned(),
                        report.block_id.clone(),
                        report.ext_key.clone(),
                        load_id,
                        obs_rev,
                        ObsState::Loading,
                        report.visible,
                        0.0,
                        0.0,
                    ),
                );
            }
            "mounted" | "visible" | "recovered" => {
                // `Observations::receive` requires Loading before Mounted for a fresh loadId.
                guard.receive(
                    view_id,
                    ObsSlot::new(
                        view_id.to_owned(),
                        report.block_id.clone(),
                        report.ext_key.clone(),
                        load_id,
                        obs_rev.clone(),
                        ObsState::Loading,
                        report.visible,
                        0.0,
                        0.0,
                    ),
                );
                let dim = if report.visible { 1.0 } else { 0.0 };
                guard.receive(
                    view_id,
                    ObsSlot::new(
                        view_id.to_owned(),
                        report.block_id.clone(),
                        report.ext_key.clone(),
                        load_id,
                        obs_rev.clone(),
                        ObsState::Mounted,
                        report.visible,
                        dim,
                        dim,
                    ),
                );
                if report.phase == "recovered" {
                    guard.draft_event(
                        view_id,
                        &report.block_id,
                        &report.ext_key,
                        "slot.recovered",
                        obs_rev.as_deref(),
                    );
                }
            }
            "parked" | "hidden" => {
                guard.receive(
                    view_id,
                    ObsSlot::new(
                        view_id.to_owned(),
                        report.block_id.clone(),
                        report.ext_key.clone(),
                        load_id,
                        obs_rev,
                        ObsState::Parked,
                        false,
                        0.0,
                        0.0,
                    ),
                );
            }
            "runtime_error" => {
                guard.receive(
                    view_id,
                    ObsSlot::new(
                        view_id.to_owned(),
                        report.block_id.clone(),
                        report.ext_key.clone(),
                        load_id,
                        obs_rev,
                        ObsState::RuntimeError,
                        report.visible,
                        0.0,
                        0.0,
                    ),
                );
            }
            "error" | "failed" => {
                let msg = report
                    .error
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("单树扩展槽位加载或渲染失败");
                guard.record_mount_error(
                    view_id,
                    &report.block_id,
                    &report.ext_key,
                    load_id,
                    obs_rev.as_deref(),
                    msg,
                );
            }
            _ => {}
        }
    })
}

#[derive(Debug, Clone)]
struct MountedSlot {
    ext_key: String,
    props: Value,
    route: InstanceRoute,
    shown: bool,
}

fn collect_node_slots(
    node: &LayoutNode,
    parent_shown: bool,
    out: &mut BTreeMap<String, (String, Value, bool)>,
) {
    match node {
        LayoutNode::Row {
            hidden, children, ..
        }
        | LayoutNode::Column {
            hidden, children, ..
        } => {
            let shown = parent_shown && !*hidden;
            for child in children {
                collect_node_slots(child, shown, out);
            }
        }
        LayoutNode::Stack {
            hidden,
            active,
            children,
            ..
        } => {
            let stack_shown = parent_shown && !*hidden;
            for child in children {
                let child_shown = stack_shown && node_id(child) == active.as_str();
                collect_node_slots(child, child_shown, out);
            }
        }
        LayoutNode::Block {
            id,
            hidden,
            content: BlockContent::Mod { mod_name, props },
            ..
        } => {
            out.insert(
                id.clone(),
                (mod_name.clone(), props.clone(), parent_shown && !*hidden),
            );
        }
        LayoutNode::Block { .. } | LayoutNode::PanelSlot { .. } => {}
    }
}

fn collect_desired_slots(
    effective: &LayoutDocument,
    active_frame: Option<&str>,
) -> BTreeMap<String, (String, Value, bool)> {
    let mut out = BTreeMap::new();
    collect_node_slots(&effective.root, true, &mut out);
    for fl in &effective.floating {
        if let BlockContent::Mod { mod_name, props } = &fl.content {
            out.insert(fl.id.clone(), (mod_name.clone(), props.clone(), true));
        }
    }
    if let Some(screen) = active_frame {
        out.insert(
            format!("frame:{screen}"),
            (format!("frame/{screen}"), json!({}), true),
        );
    }
    out
}

pub struct WorkbenchView {
    id: String,
    router: Arc<Mutex<InstanceRouter>>,
    gateway: ModSessionGateway,
    devtools_panel_provider: Option<DevToolsPanelProvider>,
    slot_report_hook: Option<SlotReportHook>,
    params: Map<String, Value>,
    mounted: Mutex<HashMap<String, MountedSlot>>,
    reports: Mutex<HashMap<String, SlotReport>>,
}

impl WorkbenchView {
    #[cfg(test)]
    pub fn open(ctx: &PlatformContext, router: Arc<Mutex<InstanceRouter>>) -> Result<Self> {
        Self::open_with_hooks(ctx, router, None, None)
    }

    pub fn open_with_hooks(
        ctx: &PlatformContext,
        router: Arc<Mutex<InstanceRouter>>,
        devtools_panel_provider: Option<DevToolsPanelProvider>,
        slot_report_hook: Option<SlotReportHook>,
    ) -> Result<Self> {
        let id = ulid::Ulid::new().to_string();
        let (mut params, computed, authored, settings, keys) = {
            let shell = ctx.shell.lock().unwrap();
            let params = ModSessionGateway::build_launch_params(&shell, &Value::Null);
            let computed = shell.compute_view();
            let authored = shell.active_layout().clone();
            let settings = shell.settings.clone();
            let keys = shell.keys.clone();
            (params, computed, authored, settings, keys)
        };
        params.insert("__ewe_view_id".into(), json!(id));
        params.insert("__ewe_chrome".into(), json!(computed.chrome));
        params.insert(
            "__ewe_layout".into(),
            json!({ "effective": computed.effective_layout, "authored": authored }),
        );
        params.insert("__ewe_state".into(), json!(computed.state_snapshot));
        params.insert("__ewe_settings".into(), json!(settings));
        params.insert("__ewe_keys".into(), json!(keys));
        params.insert("__ewe_panels".into(), json!(computed.workspace_panels));

        let mut view = Self {
            id,
            router,
            gateway: ModSessionGateway::new(ctx.gateway_context(), devtools_panel_provider.clone()),
            devtools_panel_provider,
            slot_report_hook,
            params,
            mounted: Mutex::new(HashMap::new()),
            reports: Mutex::new(HashMap::new()),
        };
        view.sync_slots(
            &computed.effective_layout,
            computed.state_snapshot.active_frame_screen.as_deref(),
        )?;
        view.params.insert("__ewe_slots".into(), view.slots_json());
        Ok(view)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn params(&self) -> Map<String, Value> {
        self.params.clone()
    }

    pub fn slots_json(&self) -> Value {
        let guard = self.mounted.lock().unwrap();
        let mut map = Map::new();
        for (copy_key, slot) in guard.iter() {
            map.insert(
                copy_key.clone(),
                json!({
                    "extKey": slot.ext_key,
                    "props": slot.props,
                    "route": slot.route,
                    "shown": slot.shown,
                }),
            );
        }
        Value::Object(map)
    }

    #[cfg(test)]
    pub fn slot_reports(&self) -> HashMap<String, SlotReport> {
        self.reports.lock().unwrap().clone()
    }

    /// Reconciles host-bound `InstanceRouter` routes with the authoritative effective layout
    /// and active Frame modal. Returns `true` if any route was mounted, updated, or unmounted.
    pub fn sync_slots(
        &self,
        effective: &LayoutDocument,
        active_frame: Option<&str>,
    ) -> Result<bool> {
        let desired = collect_desired_slots(effective, active_frame);
        let mut mounted = self.mounted.lock().unwrap();
        let mut router = self.router.lock().unwrap();
        let mut changed = false;

        // Unmount removed slots first so storage handles are cleaned up cleanly.
        let removed: Vec<String> = mounted
            .keys()
            .filter(|k| !desired.contains_key(*k))
            .cloned()
            .collect();
        for copy_key in removed {
            if let Some(old) = mounted.remove(&copy_key) {
                let _ = router.unmount(&self.id, &old.route);
                changed = true;
            }
        }

        // Mount new/changed slots or update visibility for kept-alive slots.
        for (copy_key, (ext_key, props, shown)) in desired {
            let keep = mounted
                .get(&copy_key)
                .is_some_and(|slot| slot.ext_key == ext_key && slot.props == props);
            if keep {
                let slot = mounted.get_mut(&copy_key).unwrap();
                if slot.shown != shown {
                    router.set_shown(&self.id, &slot.route, shown)?;
                    slot.shown = shown;
                    changed = true;
                }
            } else {
                let route = router.mount(&self.id, &ext_key, &copy_key, &props, shown)?;
                mounted.insert(
                    copy_key,
                    MountedSlot {
                        ext_key,
                        props,
                        route,
                        shown,
                    },
                );
                changed = true;
            }
        }
        Ok(changed)
    }

    pub fn events(
        &self,
        cursor: &mut WebEventCursor,
        width: Option<f32>,
    ) -> Vec<(&'static str, Value)> {
        let mut events = self.gateway.dirty_web_events(cursor, width);
        let needs_slot_sync = events.iter().any(|(name, _)| {
            matches!(
                *name,
                host_events::LAYOUT_CHANGED
                    | host_events::STATE_CHANGED
                    | host_events::WINDOW_CHROME_CHANGED
                    | host_events::WORKSPACE_PANELS_CHANGED
            )
        });
        if needs_slot_sync {
            let (effective, active_frame) = {
                let shell = self.gateway.context().shell.lock().unwrap();
                let computed = shell.compute_view_for_viewport(width);
                (
                    computed.effective_layout,
                    computed.state_snapshot.active_frame_screen,
                )
            };
            match self.sync_slots(&effective, active_frame.as_deref()) {
                Ok(true) => {
                    // Emit slot routes before layout/state events so newly visible slots have routes immediately.
                    events.insert(0, ("v1.tree.slots", self.slots_json()));
                }
                Ok(false) => {}
                Err(error) => log::warn!("[workbench] sync_slots failed: {error}"),
            }
        }
        events
    }

    pub async fn call(&self, method: &str, data: Value) -> Result<Value> {
        ensure!(METHODS.contains(&method), "ERR_ACCESS_DENIED: {method}");
        if method == "v1.tree.error" {
            log::warn!("[workbench] {}: {data}", self.id);
            return Ok(Value::Null);
        }
        if method == "v1.devtools.slot.report" {
            let report: SlotReport =
                serde_json::from_value(data).context("invalid slot report payload")?;
            ensure!(
                !report.block_id.trim().is_empty() && !report.ext_key.trim().is_empty(),
                "slot report requires blockId and extKey"
            );
            // Reject reports with stale loadId for the same blockId.
            let mut guard = self.reports.lock().unwrap();
            if let Some(prev) = guard.get(&report.block_id)
                && report.load_id > 0
                && report.load_id < prev.load_id
            {
                return Ok(json!({ "ok": false, "stale": true }));
            }
            if let Some(hook) = &self.slot_report_hook {
                hook(&self.id, &report);
            }
            guard.insert(report.block_id.clone(), report);
            return Ok(json!({ "ok": true }));
        }
        if method == "v1.devtools.panel.get" {
            let payload = match &self.devtools_panel_provider {
                Some(provider) => provider(),
                None => json!({ "enabled": false }),
            };
            return Ok(payload);
        }
        if matches!(
            method,
            host_methods::STORAGE_GET | host_methods::STORAGE_SET | host_methods::STORAGE_REMOVE
        ) {
            let route: InstanceRoute = serde_json::from_value(data["route"].clone())?;
            let key = data["key"]
                .as_str()
                .filter(|k| !k.is_empty())
                .context("missing storage key")?;
            let mut router = self.router.lock().unwrap();
            let store = router.storage(&self.id, &route)?;
            return match method {
                host_methods::STORAGE_GET => Ok(store.get(key).unwrap_or(Value::Null)),
                host_methods::STORAGE_SET => {
                    store.set(key, data["value"].clone())?;
                    Ok(json!({ "ok": true }))
                }
                _ => Ok(json!({ "ok": true, "removed": store.remove(key)?.is_some() })),
            };
        }
        if method == host_methods::COMMAND_NEXT {
            let route: InstanceRoute = serde_json::from_value(data["route"].clone())?;
            let router = self.router.lock().unwrap();
            return Ok(router
                .next_command(&self.id, &route)?
                .unwrap_or(Value::Null));
        }
        if method == host_methods::SNAPSHOT_READ {
            let route: InstanceRoute = serde_json::from_value(data["route"].clone())?;
            let topic = data["topic"]
                .as_str()
                .filter(|t| !t.is_empty())
                .context("missing snapshot topic")?;
            let router = self.router.lock().unwrap();
            return router.read_snapshot(&self.id, &route, topic);
        }
        self.gateway.context().registry.call(method, data).await
    }
}

impl Drop for WorkbenchView {
    fn drop(&mut self) {
        self.router.lock().unwrap().drop_view(&self.id);
    }
}
