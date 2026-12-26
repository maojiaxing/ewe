//! Phase 4A & §3.8 integration tests:
//! 1. Cross-process `ewe _trusted-ui` subprocess lifecycle: on-demand spawn, JSON Lines protocol,
//!    strict decision validation (code/digest/one-shot), auto-teardown when empty, and anti-orphan
//!    immediate exit when parent stdin closes (EOF).
//! 2. §3.8 config migration & legacy coexistence idempotency: repeated startups with user-edited
//!    files, custom directories, interrupted activation records, and legacy `mods-data/` drafts
//!    must not duplicate backups, lose user files, or corrupt legacy storage.

use ewe::bootstrap::AppContext;
use ewe_core::copy_store::CopyStorage;
use ewe_shell::layout::LayoutDocument;
use ewe_shell::paths::EwePaths;
use serde_json::json;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(feature = "desktop")]
#[test]
fn trusted_ui_subprocess_spawns_on_demand_validates_and_exits_on_eof() {
    use ewe::desktop::trusted_ui::{
        ReviewWindowSpec, TrustedApprovalSnapshot, TrustedPendingActivation, TrustedUiEvent,
        TrustedUiSupervisor,
    };

    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ewe"));
    let mut supervisor = TrustedUiSupervisor::new(exe.clone(), vec!["--headless".into()]);

    // 1. Empty snapshot + no review window MUST NOT spawn subprocess.
    supervisor
        .sync(TrustedApprovalSnapshot::default(), None)
        .unwrap();
    assert!(!supervisor.is_running());

    // 2. Non-empty snapshot spawns `ewe _trusted-ui --headless` on demand and emits Ready.
    let valid_ticket = "0123456789abcdef0123456789abcdef0123456789abcdef";
    let snap = TrustedApprovalSnapshot {
        pending_activation: Some(TrustedPendingActivation {
            code: "ACT-4A".into(),
            mod_key: "stats-demo".into(),
            layout_name: "main-stats-demo".into(),
            digest: "abcdef0123456789".into(),
            permission_version: "ewe.extension.full-business.v1".into(),
            declared_caps: "{}".into(),
            runtime_data_scope: "单树完整业务权限".into(),
        }),
        ..Default::default()
    };
    let review = ReviewWindowSpec {
        preview_id: "p-1".into(),
        title: "Preview".into(),
        url: format!("http://127.0.0.1:41234/__dev/preview.html?ticket={valid_ticket}"),
    };
    supervisor.sync(snap, Some(review)).unwrap();
    assert!(supervisor.is_running());
    let ready = supervisor
        .recv_event_timeout(Duration::from_secs(5))
        .expect("expected Ready event from real _trusted-ui subprocess");
    match ready {
        TrustedUiEvent::Ready { pid } => {
            assert_eq!(Some(pid), supervisor.child_pid());
        }
        other => panic!("expected Ready, got {other:?}"),
    }

    // 3. Parent-side decision validation rejects mismatched digest and duplicate replays.
    let now = Instant::now();
    assert!(!supervisor.validate_event(
        &TrustedUiEvent::ActivationDecision {
            code: "ACT-4A".into(),
            digest: "tampered".into(),
            allow: true,
        },
        now,
    ));
    assert!(supervisor.validate_event(
        &TrustedUiEvent::ActivationDecision {
            code: "ACT-4A".into(),
            digest: "abcdef0123456789".into(),
            allow: true,
        },
        now,
    ));
    assert!(!supervisor.validate_event(
        &TrustedUiEvent::ActivationDecision {
            code: "ACT-4A".into(),
            digest: "abcdef0123456789".into(),
            allow: true,
        },
        now,
    ));

    // 4. Syncing empty snapshot + no review tears down subprocess automatically.
    supervisor
        .sync(TrustedApprovalSnapshot::default(), None)
        .unwrap();
    assert!(!supervisor.is_running());

    // 5. Anti-orphan: closing stdin without Shutdown causes child to exit promptly on EOF.
    let mut child = Command::new(&exe)
        .args(["_trusted-ui", "--headless"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn _trusted-ui");
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(
        line.contains("\"type\":\"ready\""),
        "expected ready line, got: {line}"
    );

    // Simulate parent crash by dropping stdin pipe (EOF) without Shutdown.
    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(3);
    let exited = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let status = exited.expect("_trusted-ui subprocess must exit immediately on stdin EOF");
    assert!(status.success(), "expected clean EOF exit, got {status}");
}

#[test]
fn section_3_8_config_migration_and_legacy_coexistence_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let shipped_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("defaults");
    let paths = EwePaths {
        config_dir: tmp.path().join("config"),
        data_dir: tmp.path().join("data"),
        state_dir: tmp.path().join("state"),
        cache_dir: tmp.path().join("cache"),
    };
    fs::create_dir_all(&paths.config_dir).unwrap();
    fs::create_dir_all(&paths.data_dir).unwrap();
    fs::create_dir_all(&paths.state_dir).unwrap();
    fs::create_dir_all(&paths.cache_dir).unwrap();

    // Seed historical Web & Desktop CopyStorage drafts (§3.8).
    CopyStorage::open(
        &paths.data_dir,
        "conversation",
        &json!({ "copyId": "pane-chat" }),
    )
    .unwrap()
    .set("composer_drafts_v1", json!({ "s1": "web-historical-draft" }))
    .unwrap();
    CopyStorage::open(&paths.mods_data_dir(), "conversation", &json!({}))
        .unwrap()
        .set("composer_drafts_v1", json!({ "s1": "desktop-historical-draft" }))
        .unwrap();

    // Seed legacy `~/.config/ewe/mods/` (must stay read-only and untouched) AND a pre-existing
    // unofficial conflict in `extensions/review` (must never be overwritten).
    fs::create_dir_all(paths.config_dir.join("mods/legacy-custom")).unwrap();
    fs::write(
        paths.config_dir.join("mods/legacy-custom/mod.json"),
        r#"{"id":"mod.local.legacy-custom","name":"legacy-custom","version":"0.1.0","entry":"index.tsx"}"#,
    )
    .unwrap();
    fs::write(
        paths.config_dir.join("mods/legacy-custom/index.tsx"),
        "// legacy mount() mod\n",
    )
    .unwrap();
    fs::create_dir_all(paths.config_dir.join("extensions/review")).unwrap();
    fs::write(
        paths.config_dir.join("extensions/review/index.tsx"),
        "// pre-existing unofficial review\n",
    )
    .unwrap();

    // First boot initializes user config & extensions/ from shipped defaults.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    {
        let ctx = AppContext::init_with_options(&shipped_dir, paths.clone(), None, None, true)
            .expect("first boot should succeed");
        assert!(ctx.shell.lock().unwrap().last_error.is_none());
        assert!(!paths.config_dir.join("app").exists(), "defaults/app must never be synced to user config");
        assert!(paths.config_dir.join("extensions/installed.json").is_file());
        ctx.shutdown();
    }

    // Pre-existing unofficial conflict in `extensions/review` must remain intact.
    assert_eq!(
        fs::read_to_string(paths.config_dir.join("extensions/review/index.tsx")).unwrap(),
        "// pre-existing unofficial review\n"
    );

    // Simulate user-modified synced extension + custom user extension directory.
    let edited_ext_file = paths.config_dir.join("extensions/tasks/index.tsx");
    fs::write(&edited_ext_file, "// user custom tasks edit\n").unwrap();
    let custom_ext_dir = paths.config_dir.join("extensions/my-custom-ext");
    fs::create_dir_all(&custom_ext_dir).unwrap();
    fs::write(
        custom_ext_dir.join("extension.json"),
        r#"{"id":"mod.local.my-custom-ext","name":"my-custom-ext","version":"0.1.0","entry":"index.tsx"}"#,
    )
    .unwrap();
    fs::write(
        custom_ext_dir.join("index.tsx"),
        "export default function Custom() { return null; }\n",
    )
    .unwrap();

    // Second and third boots must be idempotent: preserve user edits once, keep conflict & custom dir,
    // leave legacy mods/ untouched, and preserve historical CopyStorage files intact.
    for _ in 0..2 {
        let ctx = AppContext::init_with_options(&shipped_dir, paths.clone(), None, None, true)
            .expect("repeated boot should succeed");
        assert!(ctx.shell.lock().unwrap().last_error.is_none());
        ctx.shutdown();
    }

    // User-edited shipped extension was preserved as `tasks-edited` ONCE (no duplicate backups).
    let backup_dirs: Vec<_> = fs::read_dir(paths.config_dir.join("extensions"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("tasks-edited"))
        .collect();
    assert_eq!(
        backup_dirs.len(),
        1,
        "repeated boots must preserve user edit once without duplicate -edited backups: {backup_dirs:?}"
    );
    assert_eq!(
        fs::read_to_string(backup_dirs[0].path().join("index.tsx")).unwrap(),
        "// user custom tasks edit\n",
        "preserved backup must contain exact user edit"
    );
    assert_eq!(
        fs::read_to_string(paths.config_dir.join("extensions/review/index.tsx")).unwrap(),
        "// pre-existing unofficial review\n"
    );
    assert!(custom_ext_dir.join("extension.json").is_file());
    assert_eq!(
        fs::read_to_string(paths.config_dir.join("mods/legacy-custom/index.tsx")).unwrap(),
        "// legacy mount() mod\n"
    );

    // Corrupt activation.json triggers RecoveryRequired and MUST halt migration without deleting files.
    let act_path = ewe_devtools::activation::record_path(&paths.state_dir).unwrap();
    fs::write(&act_path, "{corrupt-activation").unwrap();
    assert!(
        AppContext::init_with_options(&shipped_dir, paths.clone(), None, None, true).is_err(),
        "corrupt pending activation.json must stop migration and report error"
    );
    assert!(act_path.is_file(), "recovery failure must not forcibly delete activation.json");
    fs::remove_file(&act_path).unwrap();

    // Historical drafts remain readable on both Web and Desktop §3.8 paths.
    assert_eq!(
        CopyStorage::open(
            &paths.data_dir,
            "conversation",
            &json!({ "copyId": "pane-chat" }),
        )
        .unwrap()
        .get("composer_drafts_v1"),
        Some(json!({ "s1": "web-historical-draft" }))
    );
    assert_eq!(
        CopyStorage::open(&paths.mods_data_dir(), "conversation", &json!({}))
            .unwrap()
            .get("composer_drafts_v1"),
        Some(json!({ "s1": "desktop-historical-draft" }))
    );

    // Layout document preserves legacy `mod` alias and supports `to_extension_json` round-trip.
    let layout_raw = fs::read_to_string(paths.config_dir.join("layouts/main.json")).unwrap();
    let doc: LayoutDocument = serde_json::from_str(&layout_raw).unwrap();
    assert!(doc.validate().is_ok());
    let ext_json = doc.to_extension_json().unwrap();
    let reparsed: LayoutDocument = serde_json::from_value(ext_json).unwrap();
    assert_eq!(reparsed.name, doc.name);
}

#[cfg(any(feature = "web", feature = "desktop"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_worker_serves_extension_harness_and_shim_bundle_one_shot() {
    use ewe_devtools::preview_worker::{OFFICIAL_BROWSER_JS_FILES, PreviewWorkerManager};
    use ewe_shell::draft::extension as ext_draft;
    use ewe_shell::mods::builder::extension::ExtensionBuilder;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let files = ext_draft::template("stats-preview");
    let mut builder = ExtensionBuilder::default();
    let ext = builder
        .extension_draft("stats-preview", &files)
        .await
        .expect("extension_draft bundle");
    let harness = builder.preview_harness().await.expect("preview_harness bundle");

    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = tmp.path().join("cache");
    let nsh_dir = cache_dir.join("nsh-web");
    if let Ok(real_nsh) = std::env::var("EWE_TEST_NSH")
        && std::path::Path::new(&real_nsh).join("nsh.wasm").is_file()
    {
        #[cfg(unix)]
        {
            fs::create_dir_all(&cache_dir).unwrap();
            std::os::unix::fs::symlink(&real_nsh, &nsh_dir).unwrap();
        }
    } else {
        fs::create_dir_all(nsh_dir.join("browser")).unwrap();
        fs::write(nsh_dir.join("nsh.wasm"), b"\0asm\x01\0\0\0").unwrap();
        fs::write(nsh_dir.join("nsh.js"), "export async function createPlayer(){}").unwrap();
        for f in OFFICIAL_BROWSER_JS_FILES {
            fs::write(nsh_dir.join("browser").join(f), "").unwrap();
        }
    }

    let mgr = PreviewWorkerManager::new(PathBuf::from(env!("CARGO_BIN_EXE_ewe")));
    let mut payload = ewe_devtools::preview::PreviewHub::build_standalone_payload(
        "p-st-1".into(),
        "stats-preview".into(),
        "rev-st-1".into(),
        1,
        json!({
            "permissionVersion": ewe_shell::mods::extensions::PERMISSION_VERSION,
            "fullBusinessAccess": true
        }),
        ext.code.clone(),
        "two-sessions",
        "theme-dark",
    )
    .expect("build standalone payload with complete fixture theme");
    payload.harness_code = Some(harness.code.clone());

    let (port, handle) = mgr
        .issue_ticket(&cache_dir, None, payload.clone())
        .await
        .expect("issue preview ticket");
    let ticket = &handle.ticket;

    async fn http_get(port: u16, path: &str) -> String {
        let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let raw = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        sock.write_all(raw.as_bytes()).await.unwrap();
        let mut out = String::new();
        sock.read_to_string(&mut out).await.unwrap();
        out
    }

    // HTML includes harnessUrl & bundleUrl; one-shot consumption enforced (401 on reuse) on html, harness, and bundle.
    let html = http_get(port, &format!("/__dev/preview.html?ticket={ticket}")).await;
    assert!(html.starts_with("HTTP/1.1 200"), "{html}");
    assert!(html.contains("/__dev/preview.harness.js?ticket="));
    assert!(html.contains("/__dev/preview.bundle.js?ticket="));
    let html_again = http_get(port, &format!("/__dev/preview.html?ticket={ticket}")).await;
    assert!(
        html_again.starts_with("HTTP/1.1 401"),
        "html ticket must be one-shot, got: {html_again}"
    );

    let harness_resp = http_get(port, &format!("/__dev/preview.harness.js?ticket={ticket}")).await;
    assert!(harness_resp.starts_with("HTTP/1.1 200"), "{harness_resp}");
    assert!(harness_resp.contains("ewe.sdk.v1"));
    let harness_again = http_get(port, &format!("/__dev/preview.harness.js?ticket={ticket}")).await;
    assert!(
        harness_again.starts_with("HTTP/1.1 401") || harness_again.starts_with("HTTP/1.1 404"),
        "harness ticket must be one-shot, got: {harness_again}"
    );

    let bundle_resp = http_get(port, &format!("/__dev/preview.bundle.js?ticket={ticket}")).await;
    assert!(bundle_resp.starts_with("HTTP/1.1 200"), "{bundle_resp}");
    assert!(bundle_resp.contains("ewe.sdk.v1"));
    let bundle_again = http_get(port, &format!("/__dev/preview.bundle.js?ticket={ticket}")).await;
    assert!(
        bundle_again.starts_with("HTTP/1.1 401"),
        "bundle ticket must be one-shot, got: {bundle_again}"
    );

    // If real nsh-web runtime and Chromium are available, boot real Preview Harness + Shim extension in CDP!
    if std::env::var("EWE_TEST_NSH").is_ok_and(|p| std::path::Path::new(&p).join("nsh.wasm").is_file()) {
        use ewe_devtools::headless::cdp::{CdpManager, CdpTimeouts, Viewport};
        use ewe_devtools::preview::PreviewHub;
        use std::sync::Arc;

        let cdp = Arc::new(CdpManager::new(None, CdpTimeouts::default()));
        let (port2, handle2) = mgr
            .issue_ticket(&cache_dir, None, payload)
            .await
            .expect("issue second preview ticket for chromium");
        let url = format!(
            "http://127.0.0.1:{port2}/__dev/preview.html?ticket={}",
            handle2.ticket
        );
        let policy = PreviewHub::standalone_fetch_policy(port2);
        let page = cdp
            .open_isolated_page(
                policy,
                Viewport {
                    width: 420,
                    height: 640,
                    device_scale_factor: 1.0,
                },
            )
            .await
            .expect("open isolated preview page in real headless Chromium");
        page.navigate(&url)
            .await
            .expect("navigate to Preview Harness page");
        let receipt = tokio::time::timeout(Duration::from_secs(20), handle2.receipt_rx)
            .await
            .expect("timed out waiting for Preview Harness mount receipt")
            .expect("receipt channel closed");
        assert_eq!(
            receipt.state, "mounted",
            "expected Preview Harness + Shim extension to mount cleanly in Chromium, got: {:?}",
            receipt
        );
        // Poll briefly for async Blob extension activation inside Preview Harness
        let mut mounted_node = None;
        for _ in 0..40 {
            if let Ok(obs) = page.query_test_id("session-count").await
                && obs.match_count == 1
                && obs.visible
            {
                mounted_node = Some(obs);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            mounted_node.is_some(),
            "mounted Preview Harness extension should render visible session-count node"
        );
        let _ = page.close().await;
        cdp.shutdown().await;
    }

    drop(mgr);
}
