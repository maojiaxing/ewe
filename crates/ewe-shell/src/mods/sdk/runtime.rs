//! Single-tree SDK only: keep legacy Mod declarations and the draft allowlist unchanged.
use super::*;
use anyhow::ensure;
use oxc::{allocator::Allocator, parser::Parser, span::SourceType};
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SdkMode {
    Runtime,
    Shim,
}

pub(crate) const RUNTIME: &str = include_str!("../../../sdk/runtime.ts");
const EXTENSION: &str = include_str!("../../../sdk/extension.ts");
const EXTENSION_DTS: &str = include_str!("../../../sdk/dts/extension.d.ts");
const THEME: &str = include_str!("../../../sdk/theme-runtime.ts");
const TITLE: &str = include_str!("../../../sdk/ui/title-bar-region.tsx");

pub(crate) fn fingerprint() -> &'static str {
    static KEY: OnceLock<String> = OnceLock::new();
    KEY.get_or_init(|| {
        let mut hash = blake3::Hasher::new();
        for part in [
            sdk_fingerprint(),
            RUNTIME,
            EXTENSION,
            EXTENSION_DTS,
            THEME,
            TITLE,
        ] {
            hash.update(part.as_bytes()).update(&[0]);
        }
        hash.finalize().to_hex().to_string()
    })
}

// Inspect emitted JS, not TS type exports, including re-exports in ui/index.ts.
fn exports(name: &str, source: &str) -> Result<BTreeSet<String>> {
    let js = nsh_bundler::compile_module(name, source, &[])
        .map_err(|e| anyhow::anyhow!("SDK {name}: {e}"))?;
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &js, SourceType::mjs()).parse();
    ensure!(parsed.diagnostics.is_empty(), "SDK {name} 解析失败");
    let record = parsed.module_record;
    ensure!(
        record.star_export_entries.is_empty(),
        "SDK {name} 需要具名导出"
    );
    Ok(record
        .exported_bindings
        .keys()
        .map(|name| name.to_string())
        .collect())
}

fn shim(path: &Path) -> Result<()> {
    let source = fs::read_to_string(path)?;
    let mut code = String::from("const sdk = globalThis[Symbol.for(\"ewe.sdk.v1\")];\n");
    for name in exports("sdk.ts", &source)? {
        code.push_str(&format!("export const {name} = sdk.{name};\n"));
    }
    fs::write(path, code)?;
    Ok(())
}

pub fn write_package(stage: &Path, mode: SdkMode) -> Result<()> {
    write_sdk_package(stage)?;
    let pkg = stage.join("node_modules/ewe");
    let append = |file: &str, contents: &str| -> Result<()> {
        use std::io::Write;
        let mut dest = fs::OpenOptions::new().append(true).open(pkg.join(file))?;
        writeln!(dest, "\n{contents}")?;
        Ok(())
    };
    append("theme.ts", THEME)?;
    append(
        "ui/index.ts",
        r#"export { TitleBarRegion } from "./title-bar-region";"#,
    )?;
    append("index.d.ts", EXTENSION_DTS)?;
    append("index.ts", r#"export * from "./extension";"#)?;
    fs::write(pkg.join("extension.ts"), EXTENSION)?;
    match mode {
        SdkMode::Runtime => fs::write(pkg.join("ui/title-bar-region.tsx"), TITLE)?,
        SdkMode::Shim => {
            for sub in BUILTIN_SUBMODULES {
                shim(&pkg.join(sub.entry))?;
            }
            shim(&pkg.join("extension.ts"))?;
        }
    }
    Ok(())
}

#[test]
fn shim_matches_runtime_without_initializers() -> Result<()> {
    let runtime = tempfile::tempdir()?;
    let shim = tempfile::tempdir()?;
    write_package(runtime.path(), SdkMode::Runtime)?;
    write_package(shim.path(), SdkMode::Shim)?;
    let mut all = BTreeSet::new();
    for entry in BUILTIN_SUBMODULES
        .iter()
        .map(|s| s.entry)
        .chain(["extension.ts"])
    {
        let path = Path::new("node_modules/ewe").join(entry);
        let actual = fs::read_to_string(shim.path().join(&path))?;
        let expected = exports(entry, &fs::read_to_string(runtime.path().join(path))?)?;
        assert_eq!(exports(entry, &actual)?, expected);
        assert!(!actual.contains("host.on(") && !actual.contains("signal("));
        all.extend(expected);
    }
    for name in [
        "agent",
        "workspace",
        "theme",
        "TitleBarRegion",
        "View",
        "__createExtension",
        "useStorage",
    ] {
        assert!(all.contains(name), "missing {name}: {all:?}");
    }
    Ok(())
}
