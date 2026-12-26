use super::{APP, EXT, compile, panel};
use anyhow::{Result, ensure};
use nsh_engine::{Bundle, Engine, EngineConfig, HostChannel, MountSink, updates};
use nsh_package::{ApiVersion, App, Contents, Extension};

#[rustfmt::skip]
#[allow(dead_code)]
#[path = "../../../crates/ewe-shell/src/mods/signer.rs"]
mod signer;
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

fn prepare(
    support: &Path,
    profile: &nsh_package::HostProfile,
    seed: bool,
) -> Result<(Bundle, HostChannel)> {
    let updates = updates::updates_dir(support, APP);
    ensure!(updates == support.join(APP).join("updates"));
    let dir = updates.join("extensions").join(EXT);
    fs::create_dir_all(&dir)?;
    let signer = signer::LocalSigner::load_or_init(&support.join("keys"))?;
    let public = signer.root_pub.to_base64();
    let stage = move |build| -> Result<()> {
        let package = Contents::new(
            App {
                id: EXT.into(),
                name: "Probe".into(),
                version: "0.1.0".into(),
                build,
            },
            panel("probe", build)?,
        )
        .min_runtime(nsh_package::RUNTIME_VERSION)
        .extension(Extension::new(APP, ApiVersion::new(1, 0)));
        fs::write(
            dir.join("next.nshpkg"),
            nsh_package::build(&package, &signer.release_key, &signer.release_cert)?,
        )?;
        Ok(())
    };
    if seed {
        stage(1)?;
    }
    let mut bundle = Bundle::source(compile(Path::new("desktop.tsx"), None)?)
        .with_app_id(Some(APP))
        .with_main_window(Some(
            r#"{"title":"ewe P0","titleBar":{"style":"hidden","height":40,"controls":"system"}}"#,
        ))
        .with_application(Some(r#"{"quitMode":"lastWindowClosed"}"#))
        .with_capabilities_json(Some(r#"{"host":true}"#))
        .map_err(anyhow::Error::msg)?;
    ensure!(bundle.main_window.is_some() && bundle.application.is_some());
    let config = json!({
        "id": APP, "version": "0.1.0",
        "extensions": { "api": "1.0", "roots": [public] }
    });
    bundle.updater_config = Some(serde_json::to_vec(&config)?.into());
    updates::extensions_to_run(&mut bundle, None, Some(support), profile);
    let host = HostChannel::new();
    host.handle("stage", move |call| {
        let build = match call.data().as_str() {
            Some("v2") => 2,
            Some("v3") => 3,
            _ => return call.reject("unknown build"),
        };
        call.reply(stage(build).map(|_| Value::Null).map_err(|e| e.to_string()));
    });
    Ok((bundle, host))
}

struct Sink;
impl MountSink for Sink {
    fn submit(&self, _: nsh_core::MountBatch) {}
    fn report_error(&self, error: &str) {
        eprintln!("NSH: {error}");
    }
}

pub fn engine() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let support = temp.path();
    let current = updates::updates_dir(support, APP)
        .join("extensions")
        .join(EXT)
        .join("current.nshpkg");
    for expected in [1, 2, 0] {
        let sets = vec![nsh_base::registry()];
        let (bundle, host) = prepare(support, &nsh_engine::host_profile(&sets), expected == 1)?;
        let builds: Vec<_> = bundle.extensions.iter().map(|e| e.build).collect();
        let wanted = (expected != 0).then_some(expected);
        ensure!(
            builds == wanted.as_slice(),
            "cold scan: {builds:?}, expected {expected}"
        );
        let (tx, rx) = mpsc::channel();
        host.handle("report", move |call| {
            let _ = tx.send(call.data().clone());
        });
        let mut config = EngineConfig::new(bundle);
        config.data_dir = Some(support.join(APP));
        config.ui_sets = sets;
        config.host = host.clone();
        let _engine = Engine::start(config, || nsh_core::ApproxTextEngine, Sink)?;
        let send = |event, data| host.send(event, data).map_err(anyhow::Error::msg);
        let run = |action: &str| -> Result<Value> {
            if action != "boot" {
                send("run", json!(action))?;
            }
            let state = rx.recv_timeout(Duration::from_secs(8))?;
            ensure!(
                state["action"] == action && state["failure"].is_null() && state["stale"] == false,
                "{state}"
            );
            if action != "status" {
                println!("{state}");
            }
            Ok(state)
        };
        let boot = run("boot")?;
        if expected == 0 {
            ensure!(boot["active"] == json!({}) && boot["result"] == json!([]));
            break;
        }
        ensure!(boot["active"]["probe"]["version"] == expected && boot["result"][0]["ok"] == true);
        if expected == 2 {
            ensure!(run("remove")?["active"] == json!({}));
            send("pulse", Value::Null)?;
            ensure!(run("status")?["count"] == 1);
            continue;
        }
        ensure!(boot["active"]["probe"]["first"] == "#f2f4f6ff");
        ensure!(run("dark")?["color"] == "#142434ff");
        let bad = run("invalid")?;
        ensure!(bad["result"].is_string() && bad["color"] == "#142434ff" && bad["mode"] == "dark");
        ensure!(run("light")?["color"] == boot["color"]);
        for version in 1..=2 {
            if version == 2 {
                ensure!(run("v2")?["result"] == "ok");
            }
            send("pulse", Value::Null)?;
            let deadline = Instant::now() + nsh_engine::TRIAL_PERIOD + Duration::from_secs(5);
            loop {
                let state = run("status")?;
                let owner = &state["active"]["probe"];
                ensure!(
                    owner["version"] == version
                        && owner["events"] == 1
                        && state["count"] == version,
                    "{state}"
                );
                if owner["ticks"].as_u64().unwrap() > 0
                    && current.exists()
                    && fs::read_dir(current.parent().unwrap())?.all(|entry| {
                        entry.is_ok_and(|f| !f.file_name().to_string_lossy().starts_with("trying"))
                    })
                {
                    break;
                }
                ensure!(Instant::now() < deadline, "trial not confirmed: {state}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let restored = run("v3")?;
        ensure!(
            restored["result"]
                .as_str()
                .is_some_and(|s| s.contains("P0 activation v3"))
                && restored["active"]["probe"]["version"] == 2
                && restored["active"]["probe"]["generation"] == 3
        );
        send("pulse", Value::Null)?;
        ensure!(run("status")?["active"]["probe"]["events"] == 1);
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn desktop() -> Result<()> {
    #[cfg(target_os = "macos")]
    use nsh_platform_macos as platform;
    #[cfg(target_os = "windows")]
    use nsh_platform_windows as platform;
    platform::set_ui_sets(vec![nsh_base::registry()]);
    let support = &std::env::current_dir()?.join("target/desktop");
    let (bundle, host) = prepare(
        support,
        &platform::host_profile(),
        !support.join("keys").exists(),
    )?;
    host.handle("report", |call| println!("{}", call.data()));
    let options = platform::AppOptions {
        app_id: APP.into(),
        title: "ewe P0".into(),
        host,
        data_dir: Some(support.join(APP)),
        ..Default::default()
    };
    std::process::exit(
        if platform::run_app(platform::AppSource::Bundle(bundle), options)
            == std::process::ExitCode::SUCCESS
        {
            0
        } else {
            1
        },
    );
}
