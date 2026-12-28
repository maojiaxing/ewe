use super::*;
use crate::workbench::watch;
use ewe_core::copy_store::CopyStorage;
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
async fn quickjs_workbench_loads_all_14_extensions_and_survives_failures() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(60), exercise()).await?
}

async fn exercise() -> Result<()> {
    let root = std::env::temp_dir().join(format!("ewe-tree-{}", ulid::Ulid::new()));
    fs::create_dir(&root)?;
    let _cleanup = InstallRoot::temporary(root.clone());
    let mut ctx = PlatformContext::test_fixture(&root);
    ctx.dev_defaults = true;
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
    assert_eq!(bundle.extensions.len(), 14);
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
    let mut nav = None;
    let mut trigger = None;
    let mut input = None;
    let mut folder = None;
    while nav.is_none() || input.is_none() || trigger.is_none() || folder.is_none() {
        match mounts.recv().await.unwrap() {
            MountItem::ViewProps { id, props } if props.test_id.as_deref() == Some("navigator") => {
                nav = Some(id)
            }
            MountItem::ViewProps { id, props }
                if props.test_id.as_deref() == Some("chrome-app-menu-trigger") =>
            {
                trigger = Some(id)
            }
            MountItem::ViewProps { id, props }
                if props.test_id.as_deref() == Some("conversation-folder-select") =>
            {
                folder = Some(id)
            }
            MountItem::Input { id, config } if config.editable => input = Some(id),
            _ => {}
        }
    }
    assert!(failed.try_recv().is_err());
    let control = engine.control();
    control.dispatch_event(folder.unwrap(), EventKind::Press, EventPayload::None);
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
