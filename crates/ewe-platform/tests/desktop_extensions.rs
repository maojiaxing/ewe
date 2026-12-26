//! A real QuickJS VM with signed cold-start extensions; no platform window or user directories.
#![cfg(feature = "desktop")]

use anyhow::{Result, ensure};
use ewe_shell::{
    mods::{
        builder::extension::{APP_ID, ExtensionBuilder, SignedExtension, Target},
        extensions::{ExtensionSnapshot, ExtensionSource},
        signer::LocalSigner,
    },
    theme::builtin_themes,
};
use nsh_engine::{Bundle, Engine, EngineConfig, HostChannel, MountSink, updates};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

const APP: &str = r#"
import { mount, host, View, token } from 'nsh';
import { Extensions } from 'nsh/extensions';
import { __PanelContext as Slot, __component, __createExtension, onCleanup, onHostEvent, agent, theme } from 'ewe';
const events = globalThis.events = [];
const failed = [];
try {
  __createExtension('bad', { default() {}, setup() {
    onCleanup(() => failed.push('disposed'));
    onHostEvent('pulse', () => failed.push('leaked'));
    throw Error('bad setup');
  } })();
} catch (e) { failed.push(e.message); }
if (__component('bad')) throw Error('published failed setup');
function panel(key) {
  const Panel = __component(key);
  if (!Panel) return null;
  return <Slot.Provider value={{props: {blockId:key}, storage:{id:key}}}><Panel /></Slot.Provider>;
}
mount(() => <View>{panel('first')}{panel('second')}</View>);
const report = () => host.post('report', {events, failed, count:agent.sessions().length, color:token('primary'), accent:theme().accent});
host.on('remove', async () => { await Extensions.uninstall('mod.local.first'); report(); });
host.on('check', report);
Extensions.activate({}).then(results => {
  if (results.some(r => !r.ok)) throw new Error('activation failed');
  report();
});
"#;
const PANEL: &str = r#"
import { onHostEvent, onCleanup, usePanelProps, useStorage, agent } from 'ewe';
import { View } from 'ewe/ui';
export function setup() {
  onHostEvent('pulse', () => globalThis.events.push('setup'));
  onCleanup(() => globalThis.events.push('cleanup-1'));
  onCleanup(() => globalThis.events.push('cleanup-2'));
}
export default function Panel() {
  const key = usePanelProps().blockId;
  if (useStorage().id !== key || agent !== globalThis[Symbol.for('ewe.sdk.v1')].agent) throw Error('wrong SDK or instance');
  globalThis.events.push(key);
  onHostEvent('pulse', () => globalThis.events.push('pulse:' + key));
  onCleanup(() => globalThis.events.push('unmount:' + key));
  return <View testID={key} />;
}
"#;

struct Sink;
impl MountSink for Sink {
    fn submit(&self, _: nsh_core::MountBatch) {}
    fn report_error(&self, error: &str) {
        eprintln!("NSH: {error}");
    }
}

#[tokio::test]
async fn signed_shims_share_one_store_and_release_only_their_generation() -> Result<()> {
    let root = std::env::temp_dir().join(format!("ewe-desktop-ext-{}", ulid::Ulid::new()));
    let app = root.join("app");
    fs::create_dir_all(&app)?;
    fs::write(app.join("index.tsx"), APP)?;
    let mut builder = ExtensionBuilder::default();
    let module = builder.app(&app, Target::Desktop).await?;
    let signer = LocalSigner::load_or_init(&root.join("keys"))?;
    let updates = updates::updates_dir(&root, APP_ID);
    for key in ["first", "second"] {
        let dir = root.join(key);
        fs::create_dir(&dir)?;
        let id = format!("mod.local.{key}");
        fs::write(
            dir.join("extension.json"),
            json!({"id":id,"name":key,"version":"1.0.0"}).to_string(),
        )?;
        fs::write(dir.join("index.tsx"), PANEL)?;
        let snapshot = ExtensionSnapshot::read(&dir, ExtensionSource::Builtin)?;
        let baseline = snapshot.approval();
        let approved = snapshot.authorize(&[baseline])?;
        let SignedExtension::Candidate { bytes, .. } = builder
            .build_extension(&approved, &updates, &signer)
            .await?
        else {
            panic!()
        };
        let install = updates.join("extensions").join(id);
        fs::create_dir_all(&install)?;
        fs::write(install.join("next.nshpkg"), bytes)?;
    }
    let mut bundle = Bundle::source(module.code.clone())
        .with_app_id(Some(APP_ID))
        .with_capabilities_json(Some(r#"{"host":true}"#))
        .map_err(anyhow::Error::msg)?;
    bundle.updater_config = Some(
        serde_json::to_vec(&json!({"id":APP_ID, "version":"0.1.0",
        "extensions":{"api":"1.0","roots":[signer.root_pub.to_base64()]}}))?
        .into(),
    );
    let sets = vec![nsh_base::registry()];
    updates::extensions_to_run(
        &mut bundle,
        None,
        Some(&root),
        &nsh_engine::host_profile(&sets),
    );
    ensure!(bundle.extensions.len() == 2);
    let host = HostChannel::new();
    let colors = builtin_themes()["light"]
        .derive("light", "fixture", &[])
        .tokens;
    host.set_params(
        json!({"__ewe_theme":colors.to_flat_map()})
            .as_object()
            .unwrap()
            .clone(),
    );
    let fetches = Arc::new(AtomicUsize::new(0));
    let count = fetches.clone();
    host.handle("v1.agent.active.get", move |call| {
        count.fetch_add(1, Ordering::SeqCst);
        call.resolve(json!({"sessions":[]}));
    });
    let (tx, rx) = mpsc::channel();
    host.handle("report", move |call| {
        let _ = tx.send(call.data().clone());
    });
    let mut config = EngineConfig::new(bundle);
    config.data_dir = Some(root.join(APP_ID));
    config.ui_sets = sets;
    config.host = host.clone();
    let engine = Engine::start(config, || nsh_core::ApproxTextEngine, Sink)?;
    let receive = || rx.recv_timeout(Duration::from_secs(5));
    let send = |name, data| host.send(name, data).map_err(anyhow::Error::msg);
    let initial = receive()?;
    assert_eq!(initial["events"], json!(["first", "second"]));
    assert_eq!(
        initial["color"],
        format!("{}ff", colors.accent.to_lowercase())
    );
    let mut updated = colors.to_flat_map();
    updated.insert("accent".into(), "#112233".into());
    send("v1.theme.changed", json!({"tokens":updated}))?;
    send("check", Value::Null)?;
    let changed = receive()?;
    assert_eq!(changed["color"], "#112233ff");
    assert_eq!(changed["accent"], "#112233");
    updated.insert("accent".into(), "#zz".into());
    send("v1.theme.changed", json!({"tokens":updated}))?;
    send("remove", Value::Null)?;
    let removed = receive()?;
    assert!(
        removed["events"]
            .as_array()
            .unwrap()
            .contains(&json!("unmount:first"))
    );
    send("v1.agent.changed", json!({"sessions":[{"id":"s"}]}))?;
    send("pulse", Value::Null)?;
    send("check", Value::Null)?;
    let live = receive()?;
    assert_eq!(live["count"], 1);
    assert_eq!(live["color"], changed["color"]);
    assert_eq!(live["accent"], changed["accent"]);
    assert_eq!(live["failed"], json!(["disposed", "bad setup"]));
    let events = live["events"].as_array().unwrap();
    assert!(events.ends_with(&[json!("setup"), json!("pulse:second")]));
    assert_eq!(events.len(), 7, "{events:?}");
    assert!(
        events
            .windows(2)
            .any(|pair| pair == ["cleanup-2", "cleanup-1"])
    );
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
    drop(engine);
    fs::remove_dir_all(root)?;
    Ok(())
}
