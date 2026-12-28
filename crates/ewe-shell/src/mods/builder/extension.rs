//! Shared-runtime app and extension builds (`SdkMode::Runtime` for host app, `SdkMode::Shim` for extensions).
use super::{new_stage, ui_sets};
use crate::mods::{
    extensions::{AuthorizedExtension, read_files},
    sdk::runtime::{self as sdk, SdkMode},
};
use anyhow::{Result, ensure};
use nsh_bundler::{BundleOptions, bundle_async};
use oxc::{
    allocator::Allocator, ast::AstKind, ast_visit::Visit, parser::Parser, span::SourceType,
    syntax::module_record::ImportImportName,
};
use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

pub const APP_ID: &str = "dev.ewe.desktop";
const NSH: &str = "0.11.1";

#[cfg(feature = "nshpkg")]
mod package;
#[cfg(feature = "nshpkg")]
pub use package::SignedExtension;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Web,
    Desktop,
}

#[derive(Debug)]
pub struct BuiltModule {
    pub revision: String,
    pub code: String,
    pub source_map: Option<String>,
    pub assets: BTreeMap<String, Vec<u8>>,
}

/// One slot per logical build. Only trusted in-process output is reused, never arbitrary JS from disk.
#[derive(Default)]
pub struct ExtensionBuilder {
    last: Option<Arc<BuiltModule>>,
}

impl ExtensionBuilder {
    /// The caller supplies the fixed, shipped App root (not a configuration directory).
    pub async fn app(&mut self, root: &Path, target: Target) -> Result<Arc<BuiltModule>> {
        let files = read_files(&root.canonicalize()?)?;
        let adapter = match target {
            Target::Web => "web.tsx",
            Target::Desktop => "desktop.tsx",
        };
        let entry = if files.contains_key(adapter) {
            adapter
        } else {
            "index.tsx"
        };
        ensure!(files.contains_key(entry), "缺少主应用入口 {entry}");
        self.compile(&files, target, None, entry).await
    }

    pub async fn extension(
        &mut self,
        ext: &AuthorizedExtension,
        target: Target,
    ) -> Result<Arc<BuiltModule>> {
        self.compile(ext.files(), target, Some(ext), ext.entry())
            .await
    }

    /// Bundles a validated extension draft using `SdkMode::Shim` so the exact same
    /// bundle runs in both `/__dev/preview.html` (via Preview Harness) and the main workbench.
    pub async fn extension_draft(
        &mut self,
        name: &str,
        files: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Arc<BuiltModule>> {
        let manifest_bytes = files
            .get("extension.json")
            .ok_or_else(|| anyhow::anyhow!("缺少 extension.json"))?;
        crate::draft::extension::validate_manifest(name, manifest_bytes)?;
        let src_bytes = files
            .get("index.tsx")
            .ok_or_else(|| anyhow::anyhow!("缺少 index.tsx"))?;
        let src_text = std::str::from_utf8(src_bytes)?;
        crate::draft::extension::validate_source(src_text)?;
        ensure!(
            files.len() == 2,
            "单树扩展草稿仅允许包含 extension.json 和 index.tsx"
        );
        let stage = new_stage()?;
        let ext_dir = stage.path().join(name);
        fs::create_dir_all(&ext_dir)?;
        for (rel, data) in files {
            fs::write(ext_dir.join(rel), data)?;
        }
        let snapshot = crate::mods::extensions::ExtensionSnapshot::read(
            &ext_dir,
            crate::mods::extensions::ExtensionSource::User,
        )?;
        let grant = snapshot.approval();
        let authorized = snapshot.authorize(&[grant])?;
        self.extension(&authorized, Target::Web).await
    }

    /// Compiles the fixture-only Preview Harness (`SdkMode::Runtime`) used by `/__dev/preview.html`
    /// to mount a `SdkMode::Shim` extension bundle without production channels or host permissions.
    pub async fn preview_harness(&mut self) -> Result<Arc<BuiltModule>> {
        const HARNESS_TSX: &str = r#"
import { ErrorBoundary, host, mount, signal, Text } from "nsh";
import { __component, __PanelContext as PanelContext, theme } from "ewe";
import { View } from "ewe/ui";

const extKey = String(host.params.__ewe_preview_ext_key || "preview-extension");
const extId = String(host.params.__ewe_preview_ext_id || "mod.local.preview");
const extCode = String(host.params.__ewe_preview_ext_code || "");
const errorSig = signal("");
const memStore = new Map<string, unknown>();

const panelClient = {
  props: { blockId: "preview-slot" },
  storage: {
    get: async (k: string) => (memStore.has(k) ? memStore.get(k) : null),
    set: async (k: string, v: unknown) => { memStore.set(k, v); return { ok: true }; },
    remove: async (k: string) => ({ ok: true, removed: memStore.delete(k) }),
  },
};

function PreviewRoot() {
  const colors = theme();
  return (
    <View testID="ewe-slot:preview-slot" class="flex-1 flex-col" style={{ backgroundColor: colors.background }}>
      {() => {
        if (errorSig()) {
          return (
            <View testID="preview-error" class="p-4">
              <Text style={{ color: colors.blocked }}>{errorSig()}</Text>
            </View>
          );
        }
        const Panel = __component(extKey);
        if (!Panel) {
          return (
            <View testID="preview-loading" class="p-4">
              <Text style={{ color: colors.muted }}>正在加载扩展预览…</Text>
            </View>
          );
        }
        return (
          <ErrorBoundary fallback={(err) => (
            <View testID="preview-render-error" class="p-4">
              <Text style={{ color: colors.blocked }}>{String(err?.stack || err)}</Text>
            </View>
          )}>
            <PanelContext.Provider value={panelClient}>
              <Panel />
            </PanelContext.Provider>
          </ErrorBoundary>
        );
      }}
    </View>
  );
}

mount(PreviewRoot);

(async () => {
  const url = URL.createObjectURL(
    new Blob([extCode, `\n//# sourceURL=ewe-preview/${extId}.js`], { type: "text/javascript" }),
  );
  try {
    const { default: activate } = await import(url);
    if (typeof activate !== "function") throw new Error(`${extId}: missing activate`);
    activate(Object.freeze({}));
  } catch (err: any) {
    errorSig.set(String(err?.stack || err));
  } finally {
    URL.revokeObjectURL(url);
  }
})();
"#;
        let files = BTreeMap::from([("index.tsx".to_owned(), HARNESS_TSX.as_bytes().to_vec())]);
        self.compile(&files, Target::Web, None, "index.tsx").await
    }

    fn revision(
        files: &BTreeMap<String, Vec<u8>>,
        target: Target,
        ext: Option<&AuthorizedExtension>,
    ) -> String {
        let mut hash = blake3::Hasher::new();
        let kind = ext.map_or("app".to_owned(), |ext| format!("extension:{}", ext.key()));
        hash.update(format!("{NSH}:{target:?}:{kind}:{}:", sdk::fingerprint()).as_bytes());
        for (name, data) in files {
            hash.update(name.as_bytes()).update(&[0]);
            hash.update(&(data.len() as u64).to_le_bytes()).update(data);
        }
        hash.finalize().to_hex().to_string()
    }

    async fn compile(
        &mut self,
        files: &BTreeMap<String, Vec<u8>>,
        target: Target,
        ext: Option<&AuthorizedExtension>,
        entry: &str,
    ) -> Result<Arc<BuiltModule>> {
        let mode = if ext.is_some() {
            SdkMode::Shim
        } else {
            SdkMode::Runtime
        };
        let revision = Self::revision(files, target, ext);
        if let Some(hit) = &self.last
            && hit.revision == revision
        {
            return Ok(hit.clone());
        }

        let stage = new_stage()?;
        let dir = stage.path();
        let src = dir.join("src");
        let parallel_frame = ext.is_some_and(|e| {
            e.source() == crate::mods::extensions::ExtensionSource::Frame
                && entry != "index.tsx"
                && files.contains_key("mod.json")
        });
        for (name, data) in files {
            if parallel_frame && (name == "mod.json" || name == "index.tsx") {
                continue;
            }
            if ext.is_some() {
                check_module(name, data, name == entry)?;
            }
            let dest = src.join(name);
            fs::create_dir_all(dest.parent().unwrap())?;
            fs::write(dest, data)?;
        }
        fs::write(dir.join("package.json"), r#"{"type":"module"}"#)?;
        sdk::write_package(dir, mode)?;
        let mut opts = BundleOptions::default();
        opts.ui_sets = ui_sets();
        opts.split = false;
        opts.entry = dir.join("entry.ts");
        let file = serde_json::to_string(&format!("./src/{entry}"))?;
        let bridge = if let Some(ext) = ext {
            opts.extension = Some(ext.manifest().id.clone());
            let key = serde_json::to_string(ext.key())?;
            format!(
                r#"import * as ext from {file};
import {{ __createExtension }} from "ewe";
export default __createExtension({key}, ext);"#
            )
        } else {
            opts.app.id = Some(APP_ID.into());
            fs::write(dir.join("runtime.ts"), sdk::RUNTIME)?;
            format!(r#"import "./runtime"; import {file};"#)
        };
        fs::write(&opts.entry, bridge)?;
        let bundle = bundle_async(&opts).await?;
        ensure!(bundle.chunks.is_empty(), "单树入口不得分包");
        let mut assets = BTreeMap::new();
        for asset in bundle.assets {
            let path = asset.to_string_lossy().replace('\\', "/");
            let bytes = path
                .strip_prefix("src/")
                .and_then(|name| files.get(name))
                .ok_or_else(|| anyhow::anyhow!("资源不在已核准的源码快照中: {path}"))?;
            assets.insert(path, bytes.clone());
        }
        let module = Arc::new(BuiltModule {
            assets,
            revision,
            code: bundle.code,
            source_map: bundle.source_map,
        });
        self.last = Some(module.clone());
        Ok(module)
    }
}

// Resolve imports only against files in the approved snapshot or the SDK/native module tables.
fn check_module(path: &str, bytes: &[u8], entry: bool) -> Result<()> {
    let Ok(ty) = SourceType::from_path(path) else {
        ensure!(!entry, "扩展入口必须是 TS/JS 模块");
        return Ok(());
    };
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, std::str::from_utf8(bytes)?, ty).parse();
    ensure!(parsed.diagnostics.is_empty(), "{path}: 模块语法错误");
    let record = parsed.module_record;
    ensure!(
        record.dynamic_imports.is_empty(),
        "{path}: 扩展仅支持静态导入"
    );
    for spec in record.requested_modules.keys() {
        let spec = spec.as_str();
        ensure!(
            spec != "nsh/desktop" && !spec.starts_with("nsh/desktop/"),
            "{path}: 普通扩展禁止导入 {spec}（原生窗口/托盘/全局热键仅限受控主壳层使用）"
        );
        let native = spec == "nsh" || (spec.starts_with("nsh/") && !spec.contains(".."));
        let sdk = matches!(
            spec,
            "ewe" | "ewe/ui" | "ewe/agent" | "ewe/theme" | "ewe/workspace"
        );
        let mut depth = path.matches('/').count();
        let local = (spec.starts_with("./") || spec.starts_with("../"))
            && spec.split('/').all(|part| match part {
                ".." if depth == 0 => false,
                ".." => {
                    depth -= 1;
                    true
                }
                "." => true,
                "" => false,
                _ => {
                    depth += 1;
                    true
                }
            });
        ensure!(
            (native || sdk || local) && !spec.contains(['\\', ':', '%', '?', '#']),
            "{path}: 不支持导入 {spec}"
        );
    }
    #[derive(Default)]
    struct Guard<'a> {
        aliases: Vec<&'a str>,
        namespace: Vec<&'a str>,
        mount: bool,
        require: bool,
        depth: usize,
    }
    impl<'a> Visit<'a> for Guard<'_> {
        fn enter_node(&mut self, node: AstKind<'a>) {
            match node {
                AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => self.depth += 1,
                AstKind::IdentifierReference(id) if id.name == "require" => self.require = true,
                AstKind::CallExpression(call) if self.depth == 0 => {
                    let callee = call.callee.get_inner_expression();
                    self.mount |= self.aliases.iter().any(|name| callee.is_specific_id(name))
                        || self
                            .namespace
                            .iter()
                            .any(|name| callee.is_specific_member_access(name, "mount"));
                }
                _ => {}
            }
        }
        fn leave_node(&mut self, node: AstKind<'a>) {
            if matches!(
                node,
                AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
            ) {
                self.depth -= 1;
            }
        }
    }
    let mut guard = Guard::default();
    guard.aliases.push("mount");
    for import in &record.import_entries {
        if import.module_request.name != "nsh" {
            continue;
        }
        match &import.import_name {
            ImportImportName::Name(name) if name.name == "mount" => {
                guard.aliases.push(import.local_name.name.as_str())
            }
            ImportImportName::NamespaceObject => {
                guard.namespace.push(import.local_name.name.as_str())
            }
            _ => {}
        }
    }
    guard.visit_program(&parsed.program);
    ensure!(
        !guard.mount,
        "{path}: 移除顶层 mount(...)，改为 export default 组件"
    );
    ensure!(!guard.require, "{path}: 扩展仅支持静态导入");
    if entry {
        ensure!(
            record
                .local_export_entries
                .iter()
                .chain(&record.indirect_export_entries)
                .any(|e| !e.is_type && e.export_name.default_export_span().is_some()),
            "{path}: 需要 export default 组件"
        );
    }
    Ok(())
}
