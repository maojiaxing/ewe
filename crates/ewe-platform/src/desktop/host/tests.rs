use super::*;
use crate::workbench::watch;
use ewe_core::agent::SessionScope;
use ewe_core::copy_store::CopyStorage;
use ewe_core::host::HostRegistry;
use ewe_shell::module::ShellModule;
use nsh_core::desktop::DesktopCommand;
use nsh_core::file_dialog::{FileRequest, OpenDialogKind};
use nsh_core::{Command, EventKind, EventPayload, MountBatch, MountItem, NodeId, Points, Size};
use nsh_engine::{Engine, EngineConfig, MountSink};
use std::path::Path;

struct Sink(mpsc::UnboundedSender<MountItem>);
impl MountSink for Sink {
    fn submit(&self, batch: MountBatch) {
        for item in batch.items {
            let _ = self.0.send(item);
        }
    }
    fn report_error(&self, error: &str) {
        eprintln!("NSH: {error}");
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let dest_path = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &dest_path)?;
        } else {
            fs::copy(entry.path(), dest_path)?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn quickjs_workbench_loads_all_extensions_opens_main_window_and_switches_modes() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(60), exercise()).await?
}

async fn exercise() -> Result<()> {
    let root = std::env::temp_dir().join(format!("ewe-tree-{}", ulid::Ulid::new()));
    fs::create_dir(&root)?;
    let _cleanup = InstallRoot::temporary(root.clone());
    let mut ctx = PlatformContext::test_fixture(&root);
    ctx.dev_defaults = true;
    {
        let mut reg = HostRegistry::new();
        let state_tx = ctx.state_tx.clone();
        let shell_for_notify = Arc::clone(&ctx.shell);
        let agents_for_notify = Arc::clone(&ctx.agents);
        let bots_for_notify = Arc::clone(&ctx.bots);
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            crate::context::sync_workspace_context(
                &shell_for_notify,
                &agents_for_notify,
                &bots_for_notify,
            );
            let _ = state_tx.send(());
        });
        let agents_for_mode = Arc::clone(&ctx.agents);
        let snaps_for_mode = Arc::clone(&ctx.snapshots);
        let shell_mod = ShellModule::new(Arc::clone(&ctx.shell), notify).with_mode_change_handler(
            Arc::new(move |mode| {
                if let Some(scope) = SessionScope::parse(mode) {
                    let mut ag = agents_for_mode.lock().unwrap();
                    ag.sync_workbench_scope(scope);
                    ag.sync_snapshot(&mut snaps_for_mode.lock().unwrap());
                }
            }),
        );
        reg.register_module(&shell_mod);
        ctx.registry = Arc::new(reg);
    }
    let shell_ref = Arc::clone(&ctx.shell);
    let ctx_notify = ctx.clone();
    let defaults = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
    for folder in ["app", "extensions", "frame"] {
        copy_dir_recursive(&defaults.join(folder), &ctx.config_dir.join(folder))?;
    }
    let dir = ctx.config_dir.join("extensions/navigator");
    let file = dir.join("index.tsx");
    let manifest = fs::read(dir.join("extension.json"))?;
    let old = fs::read_to_string(&file)?;
    let new = old.replace("testID=\"navigator\"", "testID=\"navigator-v2\"");
    let data = ctx.paths.mods_data_dir();
    let sets = vec![nsh_base::registry()];
    let config_dir = ctx.config_dir.canonicalize()?;
    let (_watcher, changes) = watch(&config_dir)?;
    let (bundle, host, install) =
        prepare(ctx, config_dir, &nsh_engine::host_profile(&sets), changes).await?;
    assert_eq!(bundle.extensions.len(), 16);
    let (errors, mut failed) = mpsc::unbounded_channel();
    host.handle("v1.tree.error", move |call| {
        let _ = errors.send(call.data()["detail"].as_str().unwrap().to_owned());
        call.resolve(json!(null));
    });
    let (tx, mut mounts) = mpsc::unbounded_channel();
    let mut config = EngineConfig::new(bundle);
    config.host = host;
    config.ui_sets = sets;
    config.data_dir = Some(install.support_dir().join(APP_ID));
    config.environment.os = nsh_engine::Os::Windows;
    config.environment.file_requests = true;
    config.viewport = Size::new(Points(1280.), Points(820.));
    let engine = Engine::start(config, || nsh_core::ApproxTextEngine, Sink(tx))?;
    let mut opened_windows = BTreeSet::new();
    let mut pet_window_id: Option<NodeId> = None;
    let mut nav = None;
    let mut chat_sidebar = None;
    let mut trigger = None;
    let mut input = None;
    let mut mode_code = None;
    let mut saw_composer_wrapper = false;
    while !opened_windows.contains("main")
        || !opened_windows.contains("pixel-ewe-l0")
        || nav.is_none()
        || chat_sidebar.is_none()
        || input.is_none()
        || trigger.is_none()
        || mode_code.is_none()
    {
        match mounts.recv().await.unwrap() {
            MountItem::Command {
                id,
                command: Command::Desktop(cmd),
            } => {
                if let DesktopCommand::OpenWindow(open) = *cmd {
                    assert_ne!(
                        open.options.id, "pixel-ewe-l2",
                        "Studio must render inside the main window, not a separate L2 window"
                    );
                    if open.options.id == "pixel-ewe-l0" {
                        pet_window_id = Some(id);
                    }
                    opened_windows.insert(open.options.id.clone());
                }
            }
            MountItem::ViewProps { id, props } if props.test_id.as_deref() == Some("navigator") => {
                nav = Some(id)
            }
            MountItem::ViewProps { id, props }
                if props.test_id.as_deref() == Some("chat-sidebar") =>
            {
                chat_sidebar = Some(id)
            }
            MountItem::ViewProps { id, props }
                if props.test_id.as_deref() == Some("chrome-app-menu-trigger") =>
            {
                trigger = Some(id)
            }
            MountItem::ViewProps { id, props }
                if props.test_id.as_deref() == Some("chrome-mode-code") =>
            {
                mode_code = Some(id)
            }
            MountItem::ViewProps { id, props }
                if props.test_id.as_deref() == Some("conversation-composer-input") =>
            {
                saw_composer_wrapper = true;
                let _ = id;
            }
            MountItem::Input { id, config } if config.editable => {
                if saw_composer_wrapper && input.is_none() {
                    input = Some(id);
                }
            }
            _ => {}
        }
    }
    assert!(
        opened_windows.contains("main"),
        "desktop workbench must explicitly open <Window id=\"main\">"
    );
    assert!(failed.try_recv().is_err());
    let control = engine.control();
    // Switch to Code mode to verify folder picker & native folder dialog
    control.dispatch_event(mode_code.unwrap(), EventKind::Press, EventPayload::None);
    let folder = mounted(&mut mounts, "conversation-folder-select").await;
    control.dispatch_event(folder, EventKind::Press, EventPayload::None);
    let open = mounted(&mut mounts, "folder-open").await;
    control.dispatch_event(open, EventKind::Press, EventPayload::None);
    loop {
        if let MountItem::Command {
            id: root,
            command: Command::FileRequest { id, request },
        } = mounts.recv().await.unwrap()
        {
            let FileRequest::OpenDialog(dialog) = *request else {
                panic!("expected a native open dialog");
            };
            assert_eq!(dialog.kind, OpenDialogKind::Folders);
            assert!(!dialog.multiple);
            control.dispatch_event(
                root,
                EventKind::FileRequest,
                EventPayload::file_answer(id, vec![]),
            );
            break;
        }
    }
    // Enter Studio ("ewe") mode in the SAME main window: pet window hides, Studio sidebar & exit icon mount
    {
        let mut sh = shell_ref.lock().unwrap();
        sh.workspace.set_mode("ewe")?;
        sh.sync_live_snapshot();
    }
    ctx_notify.notify_state_changed();
    let mut exit_studio = None;
    let mut ewe_sidebar = None;
    let mut pet_hidden = false;
    while exit_studio.is_none() || ewe_sidebar.is_none() || !pet_hidden {
        match mounts.recv().await.unwrap() {
            MountItem::Delete { id } if Some(id) == pet_window_id => {
                pet_hidden = true;
            }
            MountItem::Command {
                command: Command::Desktop(cmd),
                ..
            } => {
                if let DesktopCommand::OpenWindow(open) = *cmd {
                    assert_ne!(
                        open.options.id, "pixel-ewe-l2",
                        "entering Studio must stay inside the main window"
                    );
                }
            }
            MountItem::ViewProps { id, props }
                if props.test_id.as_deref() == Some("chrome-mode-exit-studio") =>
            {
                exit_studio = Some(id)
            }
            MountItem::ViewProps { id, props }
                if props.test_id.as_deref() == Some("ewe-sidebar") =>
            {
                ewe_sidebar = Some(id)
            }
            _ => {}
        }
    }
    // Exiting Studio back to Code reopens the floating pet window
    control.dispatch_event(exit_studio.unwrap(), EventKind::Press, EventPayload::None);
    let mut mode_chat = None;
    let mut pet_restored = false;
    while mode_chat.is_none() || !pet_restored {
        match mounts.recv().await.unwrap() {
            MountItem::Command {
                command: Command::Desktop(cmd),
                ..
            } => {
                if let DesktopCommand::OpenWindow(open) = *cmd
                    && open.options.id == "pixel-ewe-l0"
                {
                    pet_restored = true;
                }
            }
            MountItem::ViewProps { id, props }
                if props.test_id.as_deref() == Some("chrome-mode-chat") =>
            {
                mode_chat = Some(id)
            }
            _ => {}
        }
    }
    // Switch back to Chat mode (session-1) before draft persistence checks
    control.dispatch_event(mode_chat.unwrap(), EventKind::Press, EventPayload::None);
    mounted(&mut mounts, "chat-sidebar").await;
    engine
        .control()
        .dispatch_event(trigger.unwrap(), EventKind::Press, EventPayload::None);
    mounted(&mut mounts, "chrome-app-menu").await;
    engine.control().dispatch_event(
        input.unwrap(),
        EventKind::ChangeText,
        EventPayload::Text {
            text: "草稿".into(),
            count: 1,
        },
    );
    let draft = || -> Result<_> {
        Ok(CopyStorage::open(
            &data,
            "conversation",
            &json!({"sideSlotId":"workspace-side"}),
        )?
        .get("composer_drafts_v1"))
    };
    while draft()?.is_none() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(draft()?, Some(json!({"session-1":"草稿"})));

    fs::write(&file, &new)?;
    let v2 = mounted(&mut mounts, "navigator-v2").await;
    fs::write(&file, "export default function (")?;
    let error = failed.recv().await.unwrap();
    assert!(error.contains("语法错误"), "{error}");
    while let Ok(item) = mounts.try_recv() {
        assert!(!matches!(item, MountItem::Delete {id} if id == v2));
    }
    fs::write(
        &file,
        format!("{new}\nexport function setup() {{ throw Error('P3 setup'); }}"),
    )?;
    let error = failed.recv().await.unwrap();
    assert!(error.contains("P3 setup"), "{error}");
    let restored = mounted(&mut mounts, "navigator-v2").await;
    assert_ne!(restored, v2);
    fs::remove_dir_all(&dir)?;
    assert!(failed.recv().await.unwrap().contains("找不到扩展"));
    while !matches!(mounts.recv().await.unwrap(), MountItem::Delete { id } if id == restored) {}

    fs::create_dir(&dir)?;
    fs::write(dir.join("extension.json"), manifest)?;
    fs::write(
        &file,
        "export default function Broken() { throw Error('render'); }",
    )?;
    mounted(&mut mounts, "slot-retry-navigator").await;
    engine.control().dispatch_event(
        input.unwrap(),
        EventKind::ChangeText,
        EventPayload::Text {
            text: "草稿2".into(),
            count: 2,
        },
    );
    while draft()? != Some(json!({"session-1":"草稿2"})) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Ok(())
}

async fn mounted(rx: &mut mpsc::UnboundedReceiver<MountItem>, name: &str) -> NodeId {
    loop {
        if let MountItem::ViewProps { id, props } = rx.recv().await.unwrap()
            && props.test_id.as_deref() == Some(name)
        {
            return id;
        }
    }
}

#[tokio::test]
async fn macos_titlebar_omits_hamburger_menu_and_keeps_controls_in_navigator() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(30), async {
        let root = std::env::temp_dir().join(format!("ewe-macos-tb-{}", ulid::Ulid::new()));
        fs::create_dir(&root)?;
        let _cleanup = InstallRoot::temporary(root.clone());
        let mut ctx = PlatformContext::test_fixture(&root);
        ctx.dev_defaults = true;
        let defaults = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        for folder in ["app", "extensions", "frame"] {
            copy_dir_recursive(&defaults.join(folder), &ctx.config_dir.join(folder))?;
        }
        let sets = vec![nsh_base::registry()];
        let config_dir = ctx.config_dir.canonicalize()?;
        let (_watcher, changes) = watch(&config_dir)?;
        let (bundle, host, install) =
            prepare(ctx, config_dir, &nsh_engine::host_profile(&sets), changes).await?;
        let (tx, mut mounts) = mpsc::unbounded_channel();
        let mut config = EngineConfig::new(bundle);
        config.host = host;
        config.ui_sets = sets;
        config.data_dir = Some(install.support_dir().join(APP_ID));
        config.environment.os = nsh_engine::Os::MacOs;
        config.viewport = Size::new(Points(1280.), Points(820.));
        let _engine = Engine::start(config, || nsh_core::ApproxTextEngine, Sink(tx))?;

        let mut saw_nav_collapse = false;
        let mut saw_mode_code = false;
        let mut saw_hamburger = false;
        while !saw_nav_collapse || !saw_mode_code {
            if let MountItem::ViewProps { props, .. } = mounts.recv().await.unwrap() {
                match props.test_id.as_deref() {
                    Some("chrome-app-menu-trigger") => saw_hamburger = true,
                    Some("nav-collapse") => saw_nav_collapse = true,
                    Some("chrome-mode-code") => saw_mode_code = true,
                    _ => {}
                }
            }
        }
        assert!(
            !saw_hamburger,
            "macOS titlebar must use native menu bar and omit the hamburger menu icon"
        );
        Ok(())
    })
    .await?
}
