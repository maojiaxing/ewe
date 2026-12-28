use super::*;
use crate::mods::extensions::{ExtensionSnapshot, ExtensionSource};

const PANEL: &str = r#"import { onHostEvent, agent, useStorage } from 'ewe';
import { View } from 'ewe/ui';
export function setup() { onHostEvent('probe', () => {}); }
export default function Panel() { const store = useStorage(); return <View testID="snapshot" />; }"#;

fn fixture(root: &Path, source: &str) -> Result<AuthorizedExtension> {
    let dir = root.join("sample");
    fs::create_dir_all(dir.join("src"))?;
    fs::write(
        dir.join("extension.json"),
        r#"{"id":"mod.local.sample","name":"Sample","version":"1.0.0","build":500,"entry":"src/panel.tsx"}"#,
    )?;
    fs::write(dir.join("src/panel.tsx"), source)?;
    let snapshot = ExtensionSnapshot::read(&dir, ExtensionSource::User)?;
    let approval = snapshot.approval();
    snapshot.authorize(&[approval])
}

#[tokio::test]
async fn cache_separates_targets_and_uses_only_authorized_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ext = fixture(dir.path(), PANEL)?;
    let mut builder = ExtensionBuilder::default();
    fs::write(
        ext.directory().join(ext.entry()),
        "throw new Error('modified');",
    )?;
    let web = builder.extension(&ext, Target::Web).await?;
    assert!(web.code.contains("snapshot") && web.code.contains("ewe.sdk.v1"));
    assert!(!web.code.contains("v1.agent.changed") && !web.code.contains("modified"));
    assert!(Arc::ptr_eq(
        &web,
        &builder.extension(&ext, Target::Web).await?
    ));
    let desktop = builder.extension(&ext, Target::Desktop).await?;
    assert_ne!(web.revision, desktop.revision);
    let next = fixture(dir.path(), &PANEL.replace("snapshot", "updated"))?;
    assert_ne!(
        desktop.revision,
        builder.extension(&next, Target::Desktop).await?.revision
    );
    let app = dir.path().join("app");
    fs::create_dir(&app)?;
    fs::write(
        app.join("index.tsx"),
        "import { mount, Text } from 'nsh'; mount(() => <Text>Ready</Text>);",
    )?;
    let entry = builder.app(&app, Target::Web).await?;
    assert!(entry.code.contains("ewe.sdk.v1") && entry.code.contains("v1.agent.changed"));
    assert!(!entry.code.contains("nsh/extensions"));
    assert_ne!(entry.revision, web.revision);
    Ok(())
}

#[test]
fn legacy_mount_and_external_imports_are_not_component_entries() {
    for source in [
        "mount(App);",
        "import {mount as start} from 'nsh'; start(App);",
        "import * as ui from 'nsh'; ui.mount(App);",
    ] {
        let error = check_module("entry.ts", source.as_bytes(), true).unwrap_err();
        assert!(error.to_string().contains("export default"));
    }
    for source in [
        "export const x = 1",
        "import '@ewe-ext/tasks'; export default () => null",
        "import '../other'; export default () => null",
        "import { Window } from 'nsh/desktop'; export default () => null",
        "import * as desktop from 'nsh/desktop'; export default () => null",
    ] {
        assert!(check_module("entry.ts", source.as_bytes(), true).is_err());
    }
    assert!(
        check_module(
            "entry.ts",
            b"// mount()\nexport default () => 'mount()'",
            true
        )
        .is_ok()
    );
}

#[cfg(feature = "nshpkg")]
#[tokio::test]
async fn signed_builds_reserve_before_compiling_and_reuse_only_confirmed_packages() -> Result<()> {
    use crate::mods::signer::LocalSigner;
    use nsh_package::{ApiVersion, Extension, RUNTIME_VERSION};
    let dir = tempfile::tempdir()?;
    let updates = dir.path().join("updates");
    let signer = LocalSigner::load_or_init(&dir.path().join("keys"))?;
    let bad = fixture(dir.path(), "mount(App)")?;
    let ext = fixture(dir.path(), PANEL)?;
    let mut builder = ExtensionBuilder::default();
    assert!(
        builder
            .build_extension(&bad, &updates, &signer)
            .await
            .is_err()
    );
    let SignedExtension::Candidate { build, bytes } =
        builder.build_extension(&ext, &updates, &signer).await?
    else {
        panic!()
    };
    assert_eq!(build, 2);
    let mut trust = signer.open_trust_store(&updates.join("trust"))?;
    let package = trust.verify(&bytes, RUNTIME_VERSION)?;
    assert_eq!(
        package.extension,
        Some(Extension::new(APP_ID, ApiVersion::new(1, 0)))
    );
    assert_eq!(package.app.build, build);
    let install = updates.join("extensions/mod.local.sample");
    fs::create_dir_all(&install)?;
    fs::write(install.join("current.nshpkg"), bytes)?;
    trust.accept(&package)?;
    let mut restarted = ExtensionBuilder::default();
    assert!(matches!(
        restarted.build_extension(&ext, &updates, &signer).await?,
        SignedExtension::Current { build: 2 }
    ));
    assert!(
        restarted
            .build_extension(&bad, &updates, &signer)
            .await
            .is_err()
    );
    assert!(matches!(
        restarted.build_extension(&ext, &updates, &signer).await?,
        SignedExtension::Current { build: 2 }
    ));
    let ledger = updates.join("ewe-builds/mod.local.sample.json");
    fs::remove_file(&ledger)?;
    assert!(matches!(
        restarted.build_extension(&ext, &updates, &signer).await?,
        SignedExtension::Candidate { build: 3, .. }
    ));
    let mut left = ExtensionBuilder::default();
    let mut right = ExtensionBuilder::default();
    let (a, b) = tokio::join!(
        left.build_extension(&ext, &updates, &signer),
        right.build_extension(&ext, &updates, &signer)
    );
    let state: serde_json::Value = serde_json::from_slice(&fs::read(&ledger)?)?;
    assert_eq!(state["build"], 5);
    assert!(
        matches!(a, Ok(SignedExtension::Candidate { build: 5, .. }))
            || matches!(b, Ok(SignedExtension::Candidate { build: 5, .. }))
    );
    fs::write(ledger, "invalid")?;
    assert!(
        restarted
            .build_extension(&ext, &updates, &signer)
            .await
            .is_err()
    );
    Ok(())
}
