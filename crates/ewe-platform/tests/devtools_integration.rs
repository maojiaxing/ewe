//! 跨 crate 集成测试：验证 `ewe-devtools` 与 `ewe-platform`（桌面内置 loopback Web 预览服务 + 桌面正式启用与原生复核）。
#![cfg(all(feature = "desktop", feature = "web"))]

use ewe_core::{
    agent::AgentManager,
    bot::BotStore,
    bridge::{BridgeMode, ConnectionSnapshot},
    copy_store::CopyCommandRouter,
    host::HostRegistry,
    project::ProjectStore,
    snapshot::LiveSnapshotStore,
    terminal::TerminalManager,
};
use ewe_platform::{
    context::PlatformContext,
    web::{bind_with_shared_devtools, generate_internal_web_token, runtime_builder},
};
use ewe_shell::{
    devtools::{Observations, Slot, State},
    engine::ShellEngine,
    mods::{
        builder::extension::{APP_ID, ExtensionBuilder, SignedExtension},
        catalog::{BoxFuture, ModBuildHook},
        extensions::{ExtensionSnapshot, ExtensionSource},
        signer::LocalSigner,
    },
    paths::EwePaths,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use ulid::Ulid;

#[derive(Clone)]
struct BuiltDesktopExt {
    pkg_path: PathBuf,
    revision: Option<String>,
}

struct TestDesktopExtensionHook {
    user_extensions_dir: PathBuf,
    updates_dir: PathBuf,
    signer: Arc<LocalSigner>,
    obs: Arc<Mutex<Observations>>,
    built: Arc<Mutex<HashMap<String, BuiltDesktopExt>>>,
}

impl TestDesktopExtensionHook {
    fn get(&self, key: &str) -> Option<BuiltDesktopExt> {
        self.built.lock().unwrap().get(key).cloned()
    }
}

impl ModBuildHook for TestDesktopExtensionHook {
    fn compile_and_verify(
        &self,
        mod_key: &str,
        _expected_caps: &Value,
    ) -> BoxFuture<'_, anyhow::Result<Option<String>>> {
        let key = mod_key.to_owned();
        let ext_dir = self.user_extensions_dir.join(&key);
        let updates_dir = self.updates_dir.clone();
        let signer = Arc::clone(&self.signer);
        let obs = Arc::clone(&self.obs);
        let built = Arc::clone(&self.built);
        Box::pin(async move {
            let snap = ExtensionSnapshot::read(&ext_dir, ExtensionSource::User)?;
            let digest = snap.digest().to_owned();
            let version = snap.manifest().version.clone();
            let ext_id = snap.manifest().id.clone();
            let grant = snap.approval();
            let auth = snap.authorize(&[grant])?;

            let mut builder = ExtensionBuilder::default();
            let pkg_path = updates_dir
                .join("extensions")
                .join(&ext_id)
                .join("current.nshpkg");
            match builder.build_extension(&auth, &updates_dir, &signer).await? {
                SignedExtension::Candidate { bytes, .. } => {
                    if let Some(parent) = pkg_path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&pkg_path, &bytes)?;
                }
                SignedExtension::Current { .. } => {}
            }

            let rev = {
                let mut guard = obs.lock().unwrap();
                let r = guard.source(&key, &digest);
                guard.built(&key, &r, &version);
                r
            };
            built.lock().unwrap().insert(
                key,
                BuiltDesktopExt {
                    pkg_path,
                    revision: Some(rev.clone()),
                },
            );
            Ok(Some(rev))
        })
    }

    fn invalidate(&self, mod_key: &str) {
        if let Some(entry) = self.built.lock().unwrap().remove(mod_key) {
            let _ = std::fs::remove_file(&entry.pkg_path);
        }
    }
}

fn setup_test_env(prefix: &str, mock_nsh_js: &str) -> (std::path::PathBuf, PlatformContext) {
    let root = std::env::temp_dir().join(format!("{prefix}-{}", Ulid::new()));
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let frame_dir = config_dir.join("frame");
    let nsh_dir = cache_dir.join("nsh-web");
    std::fs::create_dir_all(config_dir.join("layouts")).unwrap();
    std::fs::create_dir_all(config_dir.join("extensions")).unwrap();
    std::fs::create_dir_all(&frame_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(nsh_dir.join("browser")).unwrap();

    let defaults_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
    std::fs::write(
        config_dir.join("layouts/main.json"),
        include_str!("../../../defaults/layouts/main.json"),
    )
    .unwrap();
    ewe_shell::mods::sync::sync_shipped_extensions(
        &defaults_dir.join("extensions"),
        &config_dir.join("extensions"),
    )
    .unwrap();
    ewe_shell::mods::sync::rebuild_frame_dir(&defaults_dir.join("frame"), &frame_dir).unwrap();
    std::fs::write(nsh_dir.join("nsh.wasm"), b"\0asm\x01\0\0\0").unwrap();
    std::fs::write(nsh_dir.join("nsh.js"), mock_nsh_js).unwrap();
    for f in runtime_builder::OFFICIAL_BROWSER_JS_FILES {
        std::fs::write(nsh_dir.join("browser").join(f), "").unwrap();
    }
    ewe_shell::mods::sdk::sync_sdk_declarations(&config_dir).unwrap();

    let paths = EwePaths {
        config_dir: config_dir.clone(),
        data_dir: data_dir.clone(),
        state_dir: state_dir.clone(),
        cache_dir: cache_dir.clone(),
    };
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let shell = Arc::new(Mutex::new(
        ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots.clone())
            .unwrap(),
    ));
    let (state_tx, _) = tokio::sync::broadcast::channel(16);
    let ctx = PlatformContext {
        shell,
        snapshots,
        command_router: Arc::new(Mutex::new(CopyCommandRouter::new())),
        projects: Arc::new(Mutex::new(ProjectStore::new())),
        bots: Arc::new(Mutex::new(BotStore::new())),
        trust: Arc::new(Mutex::new(ewe_core::trust::ProjectTrustStore::new())),
        terminals: Arc::new(Mutex::new(TerminalManager::new())),
        agents: Arc::new(Mutex::new(AgentManager::new())),
        connection: Arc::new(Mutex::new(ConnectionSnapshot {
            mode: BridgeMode::LocalOnly,
            connection_mode: None,
            cloud_url: None,
            endpoint: String::new(),
            machine_id: None,
            worker_version: None,
            worker_update_available: false,
        })),
        agent_profiles: Arc::new(Mutex::new(json!([]))),
        registry: Arc::new(HostRegistry::new()),
        paths,
        dev_defaults: false,
        shipped_dir: defaults_dir.to_path_buf(),
        config_dir: config_dir.clone(),
        data_dir,
        state_dir: state_dir.clone(),
        cache_dir,
        user_mods_dir: config_dir.join("mods"),
        user_extensions_dir: config_dir.join("extensions"),
        user_frame_dir: frame_dir,
        extension_approvals: Arc::new(Mutex::new(
            ewe_shell::mods::extensions::ExtensionApprovalStore::load_or_new(
                state_dir.join("extension_approvals.json"),
            ),
        )),
        state_tx,
    };
    (root, ctx)
}

#[tokio::test]
async fn desktop_loopback_preview_server_runs_draft_capture_and_verify_with_real_browser() {
    let mock_nsh_js = r#"
export async function createPlayer(root) {
  const el = document.createElement('div');
  el.setAttribute('data-testid', 'session-count');
  el.style.cssText = 'padding:12px;font-size:16px;';
  root.appendChild(el);
  return {
    hostEvent(name, payload) {
      if (name === 'v1.agent.changed' && payload && Array.isArray(payload.sessions)) {
        el.textContent = `会话 ${payload.sessions.length}`;
      } else if (name === 'v1.theme.changed' && payload) {
        el.style.color = payload.is_dark ? '#f0efec' : '#1c1b18';
      }
    },
    async runModule(_url, _opts) {}
  };
}
"#;
    let (root, ctx) = setup_test_env("ewe-dev-b1", mock_nsh_js);
    let cache_dir = ctx.cache_dir.clone();

    let token = generate_internal_web_token().unwrap();
    assert!(token.starts_with("ewe_") && token.len() == 68);

    let shared = ewe_devtools::start_shared(ctx.dev_context(), "macos", None).unwrap();
    shared
        .obs
        .lock()
        .unwrap()
        .connect_with_platform("desk-1", "macos");
    let (listener, bound_addr, app, _web_guard) = bind_with_shared_devtools(
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        ctx,
        None,
        Some(token),
        Some(shared.clone()),
        true,
    )
    .await
    .unwrap();
    assert!(bound_addr.ip().is_loopback() && bound_addr.port() > 0);
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // 1. 生产 API 必须被随机内部鉴权锁住（未带 Token 拒绝访问）
    let mut sock = tokio::net::TcpStream::connect(bound_addr).await.unwrap();
    let req = format!("GET /api/state HTTP/1.1\r\nHost: {bound_addr}\r\nConnection: close\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    sock.read_to_string(&mut resp).await.unwrap();
    assert!(
        resp.starts_with("HTTP/1.1 401"),
        "unexpected response: {resp}"
    );

    // 2. 未挂载桌面启用 Hook 时，桌面视图具备草稿与无头预览/验证能力，ui 与 activation 仍标 unsupported
    shared.grant_for_test("desk-1", "tok-b1", "panel-toolbox", true, true);
    let caps = shared
        .authorized_for_test("dev.capabilities", "desk-1", Some("tok-b1"), &json!({}))
        .unwrap();
    assert_eq!(caps["platform"], "macos");
    assert_eq!(caps["previewMode"], "headless");
    assert!(
        caps["unsupported"]
            .as_array()
            .unwrap()
            .contains(&json!("ui"))
    );
    assert!(
        caps["unsupported"]
            .as_array()
            .unwrap()
            .contains(&json!("activation"))
    );
    assert_eq!(
        shared
            .ui_or_verify_for_test(
                "desk-1",
                Some("tok-b1"),
                "dev.ui.tree",
                &json!({"viewId": "desk-1", "previewId": "p-any"}),
            )
            .await,
        Err("unsupported")
    );

    // 3. 创建草稿 -> 检查 -> 打开 headless 预览 -> 若本机有 Chromium 则跑真实无头截图与浏览器验收
    let created = shared
        .draft_for_test(
            "desk-1",
            Some("tok-b1"),
            "dev.draft.create",
            &json!({"viewId":"desk-1","modKey":"session-stats","blockId":"workspace-side","operationId":"op-b1-create"}),
        )
        .unwrap();
    let draft_id = created["draftId"].as_str().unwrap().to_owned();
    let shared_check = shared.clone();
    let draft_id_check = draft_id.clone();
    let checked = tokio::task::spawn_blocking(move || {
        shared_check.draft_for_test(
            "desk-1",
            Some("tok-b1"),
            "dev.build.check",
            &json!({"viewId":"desk-1","draftId":draft_id_check,"operationId":"op-b1-check"}),
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(checked["status"], "checked", "{checked}");
    let rev = checked["revision"].as_str().unwrap().to_owned();

    let opened = shared
        .preview_for_test(
            "desk-1",
            Some("tok-b1"),
            "dev.preview.open",
            &json!({"viewId":"desk-1","draftId":draft_id,"revision":rev,"operationId":"op-b1-open"}),
        )
        .unwrap();
    assert_eq!(opened["mode"], "headless");
    assert_eq!(opened["state"], "ready");
    assert_eq!(opened["visible"], false);
    let preview_id = opened["previewId"].as_str().unwrap().to_owned();

    let fx = shared
        .preview_for_test(
            "desk-1",
            Some("tok-b1"),
            "dev.fixture.apply",
            &json!({"viewId":"desk-1","previewId":preview_id,"name":"three-sessions","operationId":"op-b1-fx"}),
        )
        .unwrap();
    assert_eq!(fx["fixtureSeq"], 2);

    if ewe_devtools::headless::cdp::detect_browser().is_some() {
        let shot = shared
            .ui_or_verify_for_test(
                "desk-1",
                Some("tok-b1"),
                "dev.ui.capture",
                &json!({"viewId":"desk-1","previewId":preview_id}),
            )
            .await
            .unwrap();
        assert_eq!(shot["evidenceSource"], "browser");
        assert_eq!(shot["width"], 360);
        assert_eq!(shot["height"], 640);
        let shot_id = shot["artifactId"].as_str().unwrap().to_owned();

        let report = shared
            .ui_or_verify_for_test(
                "desk-1",
                Some("tok-b1"),
                "dev.verify.run",
                &json!({"viewId":"desk-1","previewId":preview_id,"operationId":"op-b1-verify"}),
            )
            .await
            .unwrap();
        assert_eq!(report["status"], "passed", "{report}");
        assert_eq!(report["evidenceSource"], "browser");
        assert_eq!(report["unverified"], json!(["theme_readability"]));
        let light_id = report["artifacts"]["themeLight"]
            .as_str()
            .unwrap()
            .to_owned();
        let dark_id = report["artifacts"]["themeDark"]
            .as_str()
            .unwrap()
            .to_owned();

        let _ = shared
            .preview_for_test(
                "desk-1",
                Some("tok-b1"),
                "dev.preview.close",
                &json!({"viewId":"desk-1","previewId":preview_id,"operationId":"op-b1-close"}),
            )
            .unwrap();
        for id in [shot_id, light_id, dark_id] {
            assert!(
                !cache_dir
                    .join("devtools/artifacts")
                    .join(format!("{id}.png"))
                    .exists()
            );
        }
    }

    shared.shutdown_cdp_for_test().await;
    server_task.abort();
    drop(shared);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn desktop_activation_signs_nshpkg_verifies_native_mount_and_rolls_back() {
    let (root, ctx) = setup_test_env("ewe-dev-b2", "export function createPlayer(){}");
    let config_dir = ctx.config_dir.clone();
    let state_dir = ctx.state_dir.clone();
    let paths = ctx.paths.clone();

    let shared = ewe_devtools::start_shared(ctx.dev_context(), "macos", None).unwrap();
    shared
        .obs
        .lock()
        .unwrap()
        .connect_with_platform("desk-1", "macos");

    let signer = Arc::new(LocalSigner::load_or_init(&paths.signer_keys_dir()).unwrap());
    let updates_dir = nsh_engine::updates::updates_dir(&ctx.data_dir, APP_ID);
    std::fs::create_dir_all(&updates_dir).unwrap();
    let trust_store = signer.open_trust_store(&updates_dir.join("trust")).unwrap();
    let desktop_mods = Arc::new(TestDesktopExtensionHook {
        user_extensions_dir: ctx.user_extensions_dir.clone(),
        updates_dir: updates_dir.clone(),
        signer: Arc::clone(&signer),
        obs: shared.obs.clone(),
        built: Arc::new(Mutex::new(HashMap::new())),
    });
    shared.attach_desktop(desktop_mods.clone());

    let token = generate_internal_web_token().unwrap();
    let (listener, _addr, app, _web_guard) = bind_with_shared_devtools(
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        ctx.clone(),
        None,
        Some(token),
        Some(shared.clone()),
        true,
    )
    .await
    .unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    shared.grant_for_test("desk-1", "tok-b2", "panel-toolbox", true, true);

    // 1. 挂载桌面单树启用 Hook 后，桌面视图能力列表应包含 activation 且不再列在 unsupported 中
    let caps = shared
        .authorized_for_test("dev.capabilities", "desk-1", Some("tok-b2"), &json!({}))
        .unwrap();
    assert_eq!(caps["platform"], "macos");
    assert!(
        caps["methods"]
            .as_array()
            .unwrap()
            .contains(&json!("dev.activation.request"))
    );
    assert!(
        !caps["unsupported"]
            .as_array()
            .unwrap()
            .contains(&json!("activation"))
    );

    // 2. 创建草稿 -> 检查 -> 发起桌面正式启用提案
    let created = shared
        .draft_for_test(
            "desk-1",
            Some("tok-b2"),
            "dev.draft.create",
            &json!({"viewId":"desk-1","modKey":"session-stats","blockId":"workspace-side","operationId":"op-b2-create"}),
        )
        .unwrap();
    let draft_id = created["draftId"].as_str().unwrap().to_owned();
    let shared_check = shared.clone();
    let draft_id_check = draft_id.clone();
    let checked = tokio::task::spawn_blocking(move || {
        shared_check.draft_for_test(
            "desk-1",
            Some("tok-b2"),
            "dev.build.check",
            &json!({"viewId":"desk-1","draftId":draft_id_check,"operationId":"op-b2-check"}),
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(checked["status"], "checked", "{checked}");
    let rev = checked["revision"].as_str().unwrap().to_owned();

    let req = shared
        .activation_for_test(
            "desk-1",
            Some("tok-b2"),
            "dev.activation.request",
            &json!({"viewId":"desk-1","draftId":draft_id,"revision":rev,"operationId":"op-b2-act-1"}),
        )
        .unwrap();
    assert_eq!(req["status"], "pending_confirmation");
    assert_eq!(req["platform"], "macos");
    let code1 = req["code"].as_str().unwrap().to_owned();

    // 3. 模拟原生槽位收到布局切换通知后校验已签 .nshpkg 并回报 Loading -> Mounted
    let mut state_rx = ctx.state_tx.subscribe();
    let obs_clone = shared.obs.clone();
    let mods_clone = Arc::clone(&desktop_mods);
    let shell_clone = Arc::clone(&ctx.shell);
    let mount_sim = tokio::spawn(async move {
        let _ = state_rx.recv().await;
        assert_eq!(
            shell_clone.lock().unwrap().active_layout_name,
            "main-session-stats"
        );
        let entry = mods_clone
            .get("session-stats")
            .expect("desktop extension built & signed");
        let pkg_bytes = std::fs::read(&entry.pkg_path).unwrap();
        let loaded = trust_store
            .verify(&pkg_bytes, nsh_package::RUNTIME_VERSION)
            .expect("signed extension nshpkg must pass trust_store.verify");
        assert_eq!(loaded.app.id, "mod.local.session-stats");
        assert_eq!(
            loaded.extension,
            Some(nsh_package::Extension::new(
                APP_ID,
                nsh_package::ApiVersion::new(1, 0),
            ))
        );
        assert!(loaded.source.contains("session-count"));

        let mut obs = obs_clone.lock().unwrap();
        obs.receive(
            "desk-1",
            Slot::new(
                "desk-1".into(),
                "panel-session-stats".into(),
                "session-stats".into(),
                10,
                entry.revision.clone(),
                State::Loading,
                true,
                320.0,
                640.0,
            ),
        );
        assert!(obs.confirm_mounted(
            "desk-1",
            "panel-session-stats",
            "session-stats",
            10,
            entry.revision.as_deref(),
        ));
        entry.pkg_path
    });

    let activated = shared.confirm_activation_for_test(&code1).await.unwrap();
    let signed_pkg_path = mount_sim.await.unwrap();
    assert_eq!(activated["status"], "activated");
    assert_eq!(activated["platform"], "macos");
    assert_eq!(activated["liveInspect"]["instance"]["state"], "mounted");
    assert_eq!(activated["liveInspect"]["instance"]["visible"], true);
    assert!(signed_pkg_path.is_file());
    assert!(
        config_dir
            .join("extensions/session-stats/extension.json")
            .is_file()
    );
    assert!(config_dir.join("layouts/main-session-stats.json").is_file());
    assert!(
        !ewe_devtools::activation::record_path(&state_dir)
            .unwrap()
            .exists()
    );

    // 4. 宿主终端输入 rollback：切回 main、失效桌面 Hook 并删除 .nshpkg 与新增文件
    let rolled = shared.rollback_last_for_test().unwrap();
    assert_eq!(rolled["status"], "rolled_back");
    assert_eq!(rolled["switchedBack"], true);
    assert_eq!(ctx.shell.lock().unwrap().active_layout_name, "main");
    assert!(desktop_mods.get("session-stats").is_none());
    assert!(!signed_pkg_path.exists());
    assert!(!config_dir.join("extensions/session-stats").exists());
    assert!(!config_dir.join("layouts/main-session-stats.json").exists());

    // 5. 原生槽位报告挂载错误（record_mount_error）：立即失败并按事务日志自动回退清理
    let req2 = shared
        .activation_for_test(
            "desk-1",
            Some("tok-b2"),
            "dev.activation.request",
            &json!({"viewId":"desk-1","draftId":draft_id,"revision":rev,"operationId":"op-b2-act-2"}),
        )
        .unwrap();
    let code2 = req2["code"].as_str().unwrap().to_owned();

    let mut state_rx2 = ctx.state_tx.subscribe();
    let obs_err = shared.obs.clone();
    let mods_err = Arc::clone(&desktop_mods);
    let err_sim = tokio::spawn(async move {
        let _ = state_rx2.recv().await;
        let entry = mods_err.get("session-stats").unwrap();
        obs_err.lock().unwrap().record_mount_error(
            "desk-1",
            "panel-session-stats",
            "session-stats",
            11,
            entry.revision.as_deref(),
            "模拟原生槽位挂载失败",
        );
        entry.pkg_path
    });

    let err_started = Instant::now();
    let err_res = shared.confirm_activation_for_test(&code2).await;
    let err_pkg_path = err_sim.await.unwrap();
    assert_eq!(err_res, Err("recovery_required"));
    assert!(
        err_started.elapsed() < Duration::from_secs(3),
        "mount error should fast-fail instead of waiting for full timeout"
    );
    assert_eq!(ctx.shell.lock().unwrap().active_layout_name, "main");
    assert!(desktop_mods.get("session-stats").is_none());
    assert!(!err_pkg_path.exists());
    assert!(!config_dir.join("extensions/session-stats").exists());
    assert!(!config_dir.join("layouts/main-session-stats.json").exists());
    assert!(
        !ewe_devtools::activation::record_path(&state_dir)
            .unwrap()
            .exists()
    );

    // 6. 原生槽位停留在 Loading / 不可见导致复核超时：自动回退并清理
    shared.set_verify_timeout_for_test(Duration::from_millis(250));
    let req3 = shared
        .activation_for_test(
            "desk-1",
            Some("tok-b2"),
            "dev.activation.request",
            &json!({"viewId":"desk-1","draftId":draft_id,"revision":rev,"operationId":"op-b2-act-3"}),
        )
        .unwrap();
    let code3 = req3["code"].as_str().unwrap().to_owned();

    let mut state_rx3 = ctx.state_tx.subscribe();
    let obs_to = shared.obs.clone();
    let mods_to = Arc::clone(&desktop_mods);
    let to_sim = tokio::spawn(async move {
        let _ = state_rx3.recv().await;
        let entry = mods_to.get("session-stats").unwrap();
        obs_to.lock().unwrap().receive(
            "desk-1",
            Slot::new(
                "desk-1".into(),
                "panel-session-stats".into(),
                "session-stats".into(),
                12,
                entry.revision.clone(),
                State::Loading,
                false,
                0.0,
                0.0,
            ),
        );
        entry.pkg_path
    });

    let to_res = shared.confirm_activation_for_test(&code3).await;
    let to_pkg_path = to_sim.await.unwrap();
    assert_eq!(to_res, Err("recovery_required"));
    assert_eq!(ctx.shell.lock().unwrap().active_layout_name, "main");
    assert!(desktop_mods.get("session-stats").is_none());
    assert!(!to_pkg_path.exists());
    assert!(!config_dir.join("extensions/session-stats").exists());
    assert!(!config_dir.join("layouts/main-session-stats.json").exists());
    assert!(
        !ewe_devtools::activation::record_path(&state_dir)
            .unwrap()
            .exists()
    );

    shared.shutdown_cdp_for_test().await;
    server_task.abort();
    drop(shared);
    let _ = std::fs::remove_dir_all(&root);
}
