#![cfg(all(unix, feature = "web"))]

use serde_json::Value;
use std::process::Command;

#[tokio::test]
async fn defaults_are_live_sources_not_an_install_target() {
    use ewe::bootstrap::AppContext;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("defaults");
    for dir in ["mods", "frame/settings", "layouts"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let layout = root.join("layouts/main.json");
    let original = include_str!("../defaults/layouts/main.json");
    std::fs::write(&layout, original).unwrap();
    assert!(AppContext::init_defaults(&root, tmp.path(), root.join("cache")).is_err());
    let ctx = AppContext::init_defaults(&root, tmp.path(), tmp.path().join("cache")).unwrap();
    assert!(ctx.bridge.is_none());
    assert_eq!(ctx.user_mods_dir, root.canonicalize().unwrap().join("mods"));
    assert_eq!(
        ctx.user_frame_dir,
        root.canonicalize().unwrap().join("frame")
    );
    assert!(!root.join("mods/installed.json").exists());
    assert!(!root.join("ewe.d.ts").exists());
    let mut shell = ctx.shell.lock().unwrap();
    assert!(shell.apply_layout_json(original).is_err());
    shell
        .update_setting("font_size", serde_json::json!(16))
        .unwrap();
    assert!(!root.join("settings.json").exists());
    assert_eq!(std::fs::read_to_string(layout).unwrap(), original);
}

#[test]
fn no_host_no_side_effects() {
    let root = std::env::temp_dir().join(format!("ewe-test-dev-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    for (args, code) in [
        (vec!["dev", "instances"], 0),
        (vec!["dev", "inspect", "--block", "right-sidebar"], 3),
        (
            vec![
                "dev",
                "pair",
                "--block",
                "right-sidebar",
                "--scope",
                "draft",
            ],
            2,
        ),
        (vec!["dev", "diagnostics", "--since", "bad"], 2),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_ewe"))
            .env_clear()
            .env("HOME", &root)
            .env("XDG_RUNTIME_DIR", &root)
            .current_dir(&root)
            .args(&args)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        let data: Value = serde_json::from_slice(&output.stdout).unwrap();
        if code == 0 {
            assert_eq!(data["instances"], serde_json::json!([]));
        }
        if code == 3 {
            assert_eq!(data["error"]["kind"], "not_running");
        }
    }
    let output = Command::new(env!("CARGO_BIN_EXE_ewe"))
        .env_clear()
        .env("HOME", &root)
        .current_dir(&root)
        .args(["web", "--devtools", "--addr", "0.0.0.0:0"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    std::fs::remove_dir(root).unwrap();
}
