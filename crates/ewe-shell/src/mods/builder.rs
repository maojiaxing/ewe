//! 跨端 Mod 源码构建与权限预审（`mod.json` + `index.tsx` / `index.ts`）：
//! - `bundle_mod_dir`（`feature = "bundler"`）：Desktop 与 Web 共同复用，输出 JS bundle 与声明权限；
//! - `build_mod_dir`（`feature = "nshpkg"`）：在 bundle 基础上本地 Ed25519 自签 `.nshpkg` 供桌面端加载。

#[cfg(feature = "nshpkg")]
use crate::mods::signer::LocalSigner;
use anyhow::{Context, Result, bail, ensure};
use nsh_bundler::{AppInfo, BundleOptions, bundle_async, capabilities};
use nsh_core::element::description::SetDescription;
use oxc::{allocator::Allocator, ast::AstKind, ast_visit::Visit, parser::Parser, span::SourceType};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
#[cfg(feature = "nshpkg")]
use std::path::PathBuf;
use tempfile::TempDir;

pub mod extension;

#[derive(Debug, Deserialize)]
pub struct ModManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub entry: Option<String>,
}

/// 解析 Mod 入口文件：优先使用 `mod.json` 声明的 `entry`，
/// 未声明时依次查找 `index.tsx`、`index.ts`。
pub fn resolve_entry(source_dir: &Path, configured: Option<&str>) -> Result<String> {
    if let Some(entry) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let rel = Path::new(entry);
        if rel.is_absolute()
            || rel.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            bail!("Mod 入口文件 `{entry}` 不允许使用绝对路径或 `..`");
        }
        let target = source_dir.join(rel);
        let meta = fs::symlink_metadata(&target)
            .with_context(|| format!("Mod 入口文件 `{entry}` 不存在"))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            bail!("Mod 入口文件 `{entry}` 必须为目录内普通文件");
        }
        return Ok(entry.to_string());
    }
    for candidate in ["index.tsx", "index.ts"] {
        let target = source_dir.join(candidate);
        if fs::symlink_metadata(&target)
            .map(|m| !m.file_type().is_symlink() && m.is_file())
            .unwrap_or(false)
        {
            return Ok(candidate.to_string());
        }
    }
    bail!("Mod 缺少入口文件（需要 `index.tsx` 或 `index.ts`）")
}

/// 跨端通用构建产物（Web 端可直接下发 `js_code`，Desktop 端可继续打包 `.nshpkg`）
pub struct BundledMod {
    pub folder_name: String,
    pub mod_id: String,
    pub mod_name: String,
    pub version: String,
    pub js_code: String,
    pub source_map: Option<String>,
    pub declared_caps: serde_json::Value,
}

#[cfg(feature = "nshpkg")]
#[derive(Debug, Clone)]
pub struct BuiltMod {
    pub folder_name: String,
    pub mod_id: String,
    pub pkg_path: PathBuf,
    pub declared_caps: serde_json::Value,
}

fn new_stage() -> Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("ewe-stage-").rand_bytes(16);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir()?)
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            bail!("Mod 目录不允许包含符号链接: {}", entry.path().display());
        }
        let s = entry.path();
        let d = dst.join(name);
        if ft.is_dir() {
            copy_dir_all(&s, &d)?;
        } else if ft.is_file() {
            fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

/// 跨端编译 Mod 为 JS bundle 并提取 capabilities（无 `.nshpkg` 依赖）
pub async fn bundle_mod_dir(
    folder_name: &str,
    source_dir: &Path,
    build_number: u64,
) -> Result<BundledMod> {
    if source_dir.join("Cargo.toml").exists() || source_dir.join("ext").exists() {
        bail!("Mod `{folder_name}` 包含原生 Rust 代码，已被安全策略拒绝");
    }
    let manifest: ModManifest = serde_json::from_str(
        &fs::read_to_string(source_dir.join("mod.json"))
            .with_context(|| format!("读取 {folder_name}/mod.json 失败"))?,
    )?;
    let entry = resolve_entry(source_dir, manifest.entry.as_deref())?;

    let stage = new_stage()?;
    copy_dir_all(source_dir, stage.path())?;
    if !stage.path().join("nsh.json").exists() {
        fs::copy(stage.path().join("mod.json"), stage.path().join("nsh.json"))?;
    }
    bundle_staged(folder_name, stage.path(), manifest, &entry, build_number).await
}

/// 只从已校验的内存快照构建，不接受项目配置、额外资源或用户指定的路径。
pub async fn bundle_draft(name: &str, files: &BTreeMap<String, Vec<u8>>) -> Result<BundledMod> {
    let (Some(json), Some(source)) = (files.get("mod.json"), files.get("index.tsx")) else {
        bail!("草稿必须包含 mod.json 和 index.tsx");
    };
    ensure!(files.len() == 2, "草稿仅允许 mod.json 和 index.tsx");
    let caps = crate::draft::validate_manifest(name, json)?;
    let manifest: ModManifest = serde_json::from_slice(json)?;
    let source = std::str::from_utf8(source).context("index.tsx 必须是 UTF-8")?;
    check_draft_imports(source, SourceType::tsx())?;
    // NSH 在 Rolldown 解析依赖前先转换 TSX。预审转换生成的导入，实际构建仍用原文生成 source map。
    let js = nsh_bundler::compile_module("index.tsx", source, &ui_sets())
        .map_err(|_| anyhow::anyhow!("index.tsx: NSH 模块转换失败"))?;
    check_draft_imports(&js, SourceType::mjs())?;

    let stage = new_stage().context("无法创建构建暂存目录")?;
    let dir = stage.path();
    fs::write(dir.join("index.tsx"), source).context("无法写入暂存入口")?;
    // 限定包边界，且永不将用户的 mod.json 直接交给 NSH 解析 theme、resolve 等配置。
    fs::write(dir.join("package.json"), r#"{"type":"module"}"#)?;
    let config = serde_json::json!({ "capabilities": caps });
    fs::write(dir.join("nsh.json"), serde_json::to_vec(&config)?)?;
    bundle_staged(name, dir, manifest, "index.tsx", 1)
        .await
        .context("index.tsx: NSH 打包失败，请检查静态导入和组件用法")
}

fn check_draft_imports(source: &str, source_type: SourceType) -> Result<()> {
    struct Imports {
        compiled: bool,
        forbidden: bool,
    }

    impl<'a> Visit<'a> for Imports {
        fn enter_node(&mut self, kind: AstKind<'a>) {
            self.forbidden |= match kind {
                AstKind::ImportDeclaration(import) => {
                    let spec = import.source.value.as_str();
                    import.phase.is_some()
                        || import.with_clause.is_some()
                        || !(matches!(
                            spec,
                            "ewe" | "ewe/ui" | "ewe/agent" | "ewe/theme" | "ewe/workspace" | "nsh"
                        )
                            || self.compiled && spec == "nsh:rt")
                }
                AstKind::ImportExpression(_)
                | AstKind::ImportMeta(_)
                | AstKind::ExportAllDeclaration(_)
                | AstKind::ExportFromDeclaration(_)
                | AstKind::TSImportEqualsDeclaration(_)
                | AstKind::TSImportType(_)
                | AstKind::TSExternalModuleDeclaration(_) => true,
                AstKind::IdentifierReference(id) => matches!(
                    id.name.as_str(),
                    "require" | "module" | "URL" | "Worker" | "SharedWorker" | "eval" | "Function"
                ),
                AstKind::IdentifierName(id) => id.name == "require",
                AstKind::JSXAttribute(attr) => match &attr.name {
                    oxc::ast::ast::JSXAttributeName::Identifier(id) => matches!(
                        id.name.as_str(),
                        "src" | "srcSet" | "href" | "uri" | "poster" | "source"
                    ),
                    _ => true,
                },
                _ => false,
            };
        }
    }

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if let Some(error) = parsed.diagnostics.into_iter().next() {
        // 仅定位原始 TSX；不把源码、标识符或转换后的位置放进诊断。
        if source_type.is_typescript()
            && let Some(prefix) = error
                .labels
                .first()
                .and_then(|label| source.get(..label.offset() as usize))
        {
            let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
            let column = prefix
                .rsplit('\n')
                .next()
                .unwrap_or_default()
                .chars()
                .count()
                + 1;
            bail!("index.tsx:{line}:{column} TSX 语法错误");
        }
        bail!("index.tsx: 模块语法错误");
    }
    for comment in &parsed.program.comments {
        let text = comment.span.source_text(source).to_ascii_lowercase();
        ensure!(
            ![
                "@jsx",
                "sourcemappingurl",
                "sourceurl",
                "<reference",
                "<amd-dependency"
            ]
            .iter()
            .any(|key| text.contains(key)),
            "草稿不允许指定编译器指令或外部资源"
        );
    }
    let mut imports = Imports {
        compiled: source_type.is_javascript(),
        forbidden: false,
    };
    imports.visit_program(&parsed.program);
    ensure!(
        !imports.forbidden,
        "草稿仅允许静态导入 ewe、ewe/ui、ewe/agent、ewe/theme、ewe/workspace 和 nsh，不支持外部资源"
    );
    Ok(())
}

fn ui_sets() -> Vec<SetDescription> {
    vec![
        SetDescription::from(nsh_base::registry()),
        SetDescription::from(nsh_base::plot::registry()),
    ]
}

async fn bundle_staged(
    folder_name: &str,
    stage_dir: &Path,
    manifest: ModManifest,
    entry: &str,
    build_number: u64,
) -> Result<BundledMod> {
    crate::mods::sdk::write_sdk_package(stage_dir)?;
    let caps = capabilities(stage_dir)?;
    let caps_json = caps
        .as_ref()
        .map(|c| c.to_json())
        .unwrap_or(serde_json::Value::Null);

    let mut app = AppInfo::default();
    app.id = Some(manifest.id.clone());
    app.name = Some(manifest.name.clone());
    app.version = Some(manifest.version.clone());
    app.build = Some(build_number);

    let mut opts = BundleOptions::default();
    opts.entry = stage_dir.join(entry);
    opts.app = app;
    opts.ui_sets = ui_sets();

    let bundle = bundle_async(&opts)
        .await
        .map_err(|e| anyhow::anyhow!("打包 Mod `{folder_name}` 失败:\n{}", e.plain))?;

    Ok(BundledMod {
        folder_name: folder_name.to_string(),
        mod_id: manifest.id,
        mod_name: manifest.name,
        version: manifest.version,
        js_code: bundle.code,
        source_map: bundle.source_map,
        declared_caps: caps_json,
    })
}

/// 桌面端签名打包为 `.nshpkg`
#[cfg(feature = "nshpkg")]
pub async fn build_mod_dir(
    folder_name: &str,
    source_dir: &Path,
    out_dir: &Path,
    signer: &LocalSigner,
    build_number: u64,
) -> Result<BuiltMod> {
    let bundled = bundle_mod_dir(folder_name, source_dir, build_number).await?;

    let mut contents = nsh_package::Contents::new(
        nsh_package::App {
            id: bundled.mod_id.clone(),
            name: bundled.mod_name.clone(),
            version: bundled.version.clone(),
            build: build_number,
        },
        bundled.js_code,
    )
    .min_runtime(nsh_package::RUNTIME_VERSION);
    if !bundled.declared_caps.is_null() {
        contents = contents.capabilities(bundled.declared_caps.clone());
    }
    if let Some(source_map) = bundled.source_map {
        contents = contents.source_map(source_map);
    }

    let bytes = nsh_package::build(&contents, &signer.release_key, &signer.release_cert)?;
    fs::create_dir_all(out_dir)?;
    let pkg_path = out_dir.join(format!("{folder_name}-{build_number}.nshpkg"));
    fs::write(&pkg_path, bytes)?;

    Ok(BuiltMod {
        folder_name: bundled.folder_name,
        mod_id: bundled.mod_id,
        pkg_path,
        declared_caps: bundled.declared_caps,
    })
}

#[cfg(test)]
mod draft_tests {
    use super::*;

    fn files(source: &str) -> BTreeMap<String, Vec<u8>> {
        let mut files = crate::draft::template("stats");
        files.insert("index.tsx".into(), source.as_bytes().to_vec());
        files
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_same_name_builds_use_separate_stages() -> Result<()> {
        fn source_dir(marker: &str) -> Result<TempDir> {
            let dir = new_stage()?;
            for (file, bytes) in files(&format!("export const marker = '{marker}';")) {
                fs::write(dir.path().join(file), bytes)?;
            }
            Ok(dir)
        }
        let first = crate::draft::template("stats");
        let second = source_dir("second-build")?;
        let third = source_dir("third-build")?;
        let (a, b, c) = tokio::try_join!(
            bundle_draft("stats", &first),
            bundle_mod_dir("stats", second.path(), 1),
            bundle_mod_dir("stats", third.path(), 1),
        )?;
        assert!(a.js_code.contains("session-count"));
        assert!(b.js_code.contains("second-build") && !b.js_code.contains("third-build"));
        assert!(c.js_code.contains("third-build") && !c.js_code.contains("second-build"));
        assert!(a.source_map.is_some());
        assert_eq!(a.declared_caps, b.declared_caps);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_invalid_tsx_extra_files_and_manifest_options() {
        assert!(
            bundle_draft("stats", &files("const a = <View>;"))
                .await
                .is_err()
        );
        let mut draft = files("export const ok = true;");
        draft.insert("../nsh.json".into(), b"{}".to_vec());
        assert!(bundle_draft("stats", &draft).await.is_err());
        draft.remove("../nsh.json");
        for field in ["entry", "resolve", "theme", "plugins", "dependencies"] {
            let mut json: serde_json::Value = serde_json::from_slice(&draft["mod.json"]).unwrap();
            json[field] = serde_json::json!("../outside");
            let mut bad = draft.clone();
            bad.insert("mod.json".into(), serde_json::to_vec(&json).unwrap());
            assert!(bundle_draft("stats", &bad).await.is_err(), "{field}");
        }
    }

    #[test]
    fn checks_actual_dependency_nodes_before_resolution() {
        for source in [
            "import '../outside';",
            "import '/tmp/outside';",
            "import 'ewe/../outside';",
            "import 'file:///tmp/outside';",
            "import 'https://example.invalid/a';",
            "import './asset.png?url';",
            "import 'nsh:rt';",
            "import 'nsh/base';",
            r#"import '\u002e\u002e/outside';"#,
            "import data from 'ewe' with { type: 'json' };",
            "export * from 'ewe';",
            "export {x} from '../outside';",
            "import x = require('../outside');",
            "type T = import('../outside').T;",
            "import /* comment */ ('ewe');",
            "const load = (path) => import(path);",
            "require('../outside');",
            r#"requ\u0069re('../outside');"#,
            "module.require('../outside');",
            "new URL('./asset', import.meta.url);",
            "const el = <Image src='/tmp/asset.png' />;",
            "import.meta.glob('../*');",
            "/// <reference path='../outside' />",
            "//# sourceMappingURL=../outside",
            "/** @jsxImportSource ../outside */",
        ] {
            assert!(
                check_draft_imports(source, SourceType::tsx()).is_err(),
                "{source}"
            );
        }
        check_draft_imports(
            r#"// import 'another-package'
            import 'ewe'; import 'ewe/ui'; import 'ewe/agent'; import 'ewe/theme'; import 'nsh';
            const msg = "require('../outside')";"#,
            SourceType::tsx(),
        )
        .unwrap();
    }
}

#[cfg(all(test, feature = "nshpkg"))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn bundles_and_signs_all_shipped_mods_and_frames() {
        use crate::mods::builder::extension::{ExtensionBuilder, SignedExtension, Target};
        use crate::mods::extensions::{ExtensionSnapshot, ExtensionSource};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("ewe-build-test-{}-{nanos}", std::process::id()));
        let keys_dir = base.join("keys");
        let updates_dir = base.join("updates");
        let signer = LocalSigner::load_or_init(&keys_dir).unwrap();

        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("defaults");

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut builder = ExtensionBuilder::default();
        let app = rt
            .block_on(builder.app(&defaults_dir.join("app"), Target::Desktop))
            .expect("defaults/app desktop bundle");
        assert!(!app.code.is_empty());

        let mut count = 0;
        for (sub, source) in [
            ("extensions", ExtensionSource::Builtin),
            ("frame", ExtensionSource::Frame),
        ] {
            for entry in fs::read_dir(defaults_dir.join(sub)).unwrap() {
                let src = entry.unwrap().path();
                if !src.join("extension.json").is_file() {
                    continue;
                }
                let name = src.file_name().unwrap().to_str().unwrap();
                let snap = ExtensionSnapshot::read(&src, source)
                    .unwrap_or_else(|e| panic!("failed to read {sub}/{name}: {e}"));
                let grant = snap.approval();
                let auth = snap.authorize(&[grant]).unwrap();
                let signed = rt
                    .block_on(
                        ExtensionBuilder::default()
                            .build_extension(&auth, &updates_dir, &signer),
                    )
                    .unwrap_or_else(|e| panic!("failed to build {sub}/{name}: {e}"));
                match signed {
                    SignedExtension::Candidate { bytes, .. } => {
                        assert!(!bytes.is_empty(), "empty signed package for {sub}/{name}");
                    }
                    SignedExtension::Current { .. } => {}
                }
                count += 1;
            }
        }
        assert_eq!(count, 14, "expected 9 extensions + 5 frames under defaults/");

        let _ = fs::remove_dir_all(&base);
    }
}
