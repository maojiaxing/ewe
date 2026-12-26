use anyhow::{Result, ensure};
use nsh_bundler::{BundleOptions, bundle};
use std::{fs, path::Path};

mod native;

const APP: &str = "dev.ewe.desktop";
const EXT: &str = "mod.local.probe";

fn compile(entry: &Path, extension: Option<&str>) -> Result<String> {
    let mut options = BundleOptions::default();
    options.entry = entry.canonicalize()?;
    options.ui_sets = vec![nsh_base::registry().into()];
    options.extension = extension.map(str::to_owned);
    options.split = false;
    let result = bundle(&options)?;
    ensure!(result.chunks.is_empty());
    Ok(result.code)
}

fn panel(slot: &str, version: u64) -> Result<String> {
    let dir = tempfile::tempdir()?;
    let entry = dir.path().join("entry.tsx");
    fs::write(
        &entry,
        format!(
            "const slot = {slot:?}, version = {version};\n{}",
            include_str!("../panel.tsx")
        ),
    )?;
    compile(&entry, Some(&format!("mod.local.{slot}")))
}

fn main() -> Result<()> {
    std::env::set_current_dir(env!("CARGO_MANIFEST_DIR"))?;
    match std::env::args().nth(1).as_deref() {
        Some("web") => {
            let out = Path::new("target/web");
            fs::create_dir_all(out)?;
            fs::write(out.join("app.js"), compile(Path::new("web.ts"), None)?)?;
            for version in 1..=3 {
                fs::write(out.join(format!("v{version}.js")), panel("probe", version)?)?;
            }
            fs::write(out.join("peer.js"), panel("peer", 1)?)?;
            Ok(())
        }
        Some("invalid") => {
            let dir = tempfile::tempdir()?;
            let entry = dir.path().join("broken.tsx");
            fs::write(
                &entry,
                "export default function activate() { return <View>;",
            )?;
            compile(&entry, Some(EXT))?;
            anyhow::bail!("invalid extension compiled")
        }
        Some("engine") => native::engine(),
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        Some("desktop") => native::desktop(),
        _ => anyhow::bail!("expected web | engine | desktop (Windows/macOS)"),
    }
}
