use super::*;
use ewe_core::copy_store::CopyStorage;

#[tokio::test]
async fn builds_app_and_all_14_shipped_extensions_for_web() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../defaults")
        .canonicalize()?;
    assert_eq!(ALL_EXTENSIONS.len(), 14);
    let mut catalog = Catalog::default();
    for key in std::iter::once("app").chain(ALL_EXTENSIONS.iter().copied()) {
        catalog
            .build(&root, key, &mut ExtensionBuilder::default(), None)
            .await;
    }
    assert!(catalog.errors.is_empty(), "{:?}", catalog.errors);
    assert_eq!(catalog.modules.len(), 15);
    assert_eq!(
        catalog.manifest()["extensions"].as_array().unwrap().len(),
        14
    );
    let app = &catalog.modules["app"].code;
    assert!(app.contains("v1.extension.reloaded") && !app.contains("nsh/extensions"));
    assert!(builtin(&root, "nonexistent-ext").is_err());
    Ok(())
}

#[tokio::test]
async fn view_routes_are_host_bound_preserve_legacy_drafts_and_deny_approval_rpcs() -> Result<()> {
    let root = std::env::temp_dir().join(format!("ewe-tree-view-{}", ulid::Ulid::new()));
    let mut ctx = PlatformContext::test_fixture(&root);
    // Pre-seed legacy Web CopyStorage file for pane-chat (§3.8 compatibility).
    CopyStorage::open(
        &ctx.paths.data_dir,
        "conversation",
        &json!({ "copyId": "pane-chat" }),
    )?
    .set("composer_drafts_v1", json!({ "session-1": "legacy-draft" }))?;

    let router = Arc::new(Mutex::new(InstanceRouter::new(
        &ctx.paths,
        InstancePlatform::Web,
        ctx.command_router.clone(),
        ctx.snapshots.clone(),
    )));
    // WorkbenchView works in both standard user-config mode and dev-defaults mode.
    let user_mode = WorkbenchView::open(&ctx, router.clone())?;
    drop(user_mode);
    ctx.dev_defaults = true;
    let a = WorkbenchView::open(&ctx, router.clone())?;
    let b = WorkbenchView::open(&ctx, router)?;
    let chat_route = |view: &WorkbenchView| view.params()["__ewe_slots"]["pane-chat"]["route"].clone();

    // Reads pre-existing legacy draft and writes back to the same path.
    assert_eq!(
        a.call(
            host_methods::STORAGE_GET,
            json!({ "route": chat_route(&a), "key": "composer_drafts_v1" })
        )
        .await?,
        json!({ "session-1": "legacy-draft" })
    );
    a.call(
        host_methods::STORAGE_SET,
        json!({ "route": chat_route(&a), "key": "draft", "value": "saved" }),
    )
    .await?;
    // Cross-view route forging is rejected.
    assert!(
        b.call(
            host_methods::STORAGE_GET,
            json!({ "route": chat_route(&a), "key": "draft" })
        )
        .await
        .is_err()
    );
    // View B using its own host-bound route shares the same persisted file.
    assert_eq!(
        b.call(
            host_methods::STORAGE_GET,
            json!({ "route": chat_route(&b), "key": "draft" })
        )
        .await?,
        "saved"
    );

    // Slot report rejects stale loadId.
    assert_eq!(
        a.call(
            "v1.devtools.slot.report",
            json!({
                "blockId": "pane-chat",
                "extKey": "conversation",
                "loadId": 5,
                "revision": "r5",
                "phase": "mounted",
                "visible": true
            })
        )
        .await?["ok"],
        true
    );
    assert_eq!(
        a.call(
            "v1.devtools.slot.report",
            json!({
                "blockId": "pane-chat",
                "extKey": "conversation",
                "loadId": 3,
                "revision": "r3",
                "phase": "loading",
                "visible": true
            })
        )
        .await?["stale"],
        true
    );

    // Pairing, activation, trust decisions, and unknown methods are always denied.
    for method in [
        "v1.devtools.pair.decide",
        "v1.devtools.activation.confirm",
        "v1.trust.approve",
        "v1.unknown.method",
    ] {
        let err = a.call(method, json!({})).await.unwrap_err();
        assert!(err.to_string().contains("ERR_ACCESS_DENIED"), "{method}: {err}");
    }
    drop((a, b, ctx));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test]
async fn preview_harness_and_extension_draft_bundle() -> Result<()> {
    let files = ewe_shell::draft::extension::template("stats-demo");
    let caps = ewe_shell::draft::extension::validate_manifest(
        "stats-demo",
        &files["extension.json"],
    )?;
    assert_eq!(
        caps["permissionVersion"],
        ewe_shell::mods::extensions::PERMISSION_VERSION
    );
    let src = std::str::from_utf8(&files["index.tsx"])?;
    ewe_shell::draft::extension::validate_source(src)?;

    let mut builder = ExtensionBuilder::default();
    let ext = builder.extension_draft("stats-demo", &files).await?;
    let harness = builder.preview_harness().await?;
    assert!(
        ext.code.contains("ewe.sdk.v1"),
        "extension draft must use SdkMode::Shim forwarding to ewe.sdk.v1"
    );
    assert!(
        harness.code.contains("ewe.sdk.v1"),
        "preview harness must initialize Runtime ewe.sdk.v1"
    );
    assert!(harness.code.contains("__ewe_preview"));
    Ok(())
}

#[tokio::test]
async fn slot_reports_feed_observations_and_reject_stale() -> Result<()> {
    let root = std::env::temp_dir().join(format!("ewe-tree-obs-{}", ulid::Ulid::new()));
    let mut ctx = PlatformContext::test_fixture(&root);
    ctx.dev_defaults = true;
    let obs = Arc::new(Mutex::new(Observations::new(
        "inst-p4a".into(),
        ctx.registry.method_names(),
    )));
    let router = Arc::new(Mutex::new(InstanceRouter::new(
        &ctx.paths,
        InstancePlatform::Web,
        ctx.command_router.clone(),
        ctx.snapshots.clone(),
    )));
    let view = WorkbenchView::open_with_hooks(
        &ctx,
        router,
        None,
        Some(make_slot_report_hook(obs.clone())),
    )?;
    obs.lock().unwrap().connect(view.id());

    // Report loading -> mounted -> stale loadId rejected -> recovered -> error
    assert_eq!(
        view.call(
            "v1.devtools.slot.report",
            json!({
                "blockId": "pane-chat",
                "extKey": "conversation",
                "loadId": 2,
                "revision": "rev-2",
                "phase": "mounted",
                "visible": true
            })
        )
        .await?["ok"],
        true
    );
    assert_eq!(
        view.call(
            "v1.devtools.slot.report",
            json!({
                "blockId": "pane-chat",
                "extKey": "conversation",
                "loadId": 1,
                "revision": "rev-1",
                "phase": "mounted",
                "visible": true
            })
        )
        .await?["stale"],
        true
    );
    assert_eq!(
        view.call(
            "v1.devtools.slot.report",
            json!({
                "blockId": "pane-chat",
                "extKey": "conversation",
                "loadId": 3,
                "revision": "rev-3",
                "phase": "recovered",
                "visible": true
            })
        )
        .await?["ok"],
        true
    );
    assert_eq!(
        view.call(
            "v1.devtools.slot.report",
            json!({
                "blockId": "pane-nav",
                "extKey": "navigator",
                "loadId": 1,
                "revision": "rev-nav",
                "phase": "error",
                "visible": true,
                "error": "boom"
            })
        )
        .await?["ok"],
        true
    );

    let events = obs
        .lock()
        .unwrap()
        .events(view.id(), "pane-chat", "conversation", 0);
    let items = events["items"].as_array().unwrap();
    assert!(
        items.iter().any(|e| e["kind"] == "slot.recovered"),
        "expected slot.recovered event in Observations: {items:?}"
    );
    let diags = obs
        .lock()
        .unwrap()
        .diagnostics(view.id(), "pane-nav", "navigator", 0);
    assert!(
        !diags["items"].as_array().unwrap().is_empty(),
        "expected mount error diagnostic recorded for pane-nav"
    );

    drop((view, ctx));
    fs::remove_dir_all(root)?;
    Ok(())
}
