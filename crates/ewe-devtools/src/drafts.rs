//! M2：一次配对内的草稿与候选。磁盘上的 meta.json 不是授权或候选身份来源。
pub(crate) mod files;

use crate::{
    runtime_hooks::DevContext,
    service::{RpcResult, Service},
};
use anyhow::{Result, ensure};
use ewe_shell::{
    draft,
    layout::{LayoutDocument, LayoutNode},
    mods::{
        builder::{bundle_draft, extension::ExtensionBuilder},
        sdk,
    },
};
use files::{Files, Tree, digest, hashes, read, write_new};
use serde_json::{Value, json};
use std::fs::File;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use ulid::Ulid;

pub(crate) const PRIMARY_SKILL: &str = "mod-evolution";
pub(crate) const SKILLS: &[(&str, &[u8])] = &[
    (
        "mod-evolution",
        include_bytes!("../../../.agents/skills/mod-evolution/SKILL.md"),
    ),
    (
        "mod-authoring",
        include_bytes!("../../../.agents/skills/mod-authoring/SKILL.md"),
    ),
    (
        "ui-spec",
        include_bytes!("../../../.agents/skills/ui-spec/SKILL.md"),
    ),
    (
        "ui-inspect",
        include_bytes!("../../../.agents/skills/ui-inspect/SKILL.md"),
    ),
];

pub(crate) fn skill_names() -> Vec<&'static str> {
    SKILLS.iter().map(|(name, _)| *name).collect()
}
pub(super) const SLOT: &str = "workspace-side";
pub(crate) fn is_draft_slot(block: &str) -> bool {
    block == SLOT || block == "panel-toolbox"
}
pub(super) const METHODS: &[&str] = &[
    "dev.draft.create",
    "dev.draft.status",
    "dev.build.check",
    "dev.draft.discard",
];

#[derive(Default)]
pub(super) struct Workspace {
    drafts: HashMap<String, Arc<Mutex<Draft>>>,
    operations: HashMap<String, (String, Option<RpcResult>)>,
    operation_order: std::collections::VecDeque<String>,
}

pub(super) struct CheckedCandidate {
    pub(super) mod_key: String,
    pub(super) js_code: String,
    pub(super) harness_code: Option<String>,
    pub(super) declared_caps: Value,
}

pub(super) fn operation_signature(method: &str, p: &Value) -> Result<String, &'static str> {
    Ok(digest(
        &canonical(json!([method, p])).map_err(|_| "invalid_params")?,
    ))
}

pub(super) enum OperationStart {
    Started(OperationGuard),
    Replay(RpcResult),
}

/// RAII 操作占位守卫：异步取消、提前返回或 panic 未调用 `finish` 时，
/// `Drop` 自动清理 `Workspace::operations` 中未完成的 `None` 占位，避免永久报 `busy` 或占满 256 上限。
pub(super) struct OperationGuard {
    workspace: Arc<Mutex<Workspace>>,
    id: String,
    finished: bool,
}

impl OperationGuard {
    pub(super) fn finish(mut self, result: &RpcResult) {
        finish_operation(&self.workspace, &self.id, result);
        self.finished = true;
    }

    pub(super) fn cancel(mut self) {
        abort_operation(&self.workspace, &self.id);
        self.finished = true;
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        if !self.finished {
            abort_operation(&self.workspace, &self.id);
        }
    }
}

pub(super) fn begin_operation_guard(
    workspace: &Arc<Mutex<Workspace>>,
    id: &str,
    signature: String,
) -> Result<OperationStart, &'static str> {
    if let Some(prior) = begin_operation(workspace, id, signature)? {
        return Ok(OperationStart::Replay(prior));
    }
    Ok(OperationStart::Started(OperationGuard {
        workspace: Arc::clone(workspace),
        id: id.to_owned(),
        finished: false,
    }))
}

fn abort_operation(workspace: &Mutex<Workspace>, id: &str) {
    let mut ws = workspace.lock().unwrap_or_else(|e| e.into_inner());
    if ws.operations.get(id).is_some_and(|(_, res)| res.is_none()) {
        ws.operations.remove(id);
        ws.operation_order.retain(|k| k != id);
    }
}

pub(super) fn begin_operation(
    workspace: &Mutex<Workspace>,
    id: &str,
    signature: String,
) -> Result<Option<RpcResult>, &'static str> {
    let mut ws = workspace.lock().unwrap();
    if let Some((sig, prior)) = ws.operations.get(id) {
        if sig != &signature {
            return Err("invalid_params");
        }
        return Ok(Some(prior.clone().unwrap_or(Err("busy"))));
    }
    if ws.operations.len() >= 256 {
        // 淘汰最早一条已完成的幂等记录，避免活跃会话满 256 次后永久返回 busy。
        let evict_idx = ws
            .operation_order
            .iter()
            .position(|k| ws.operations.get(k).is_some_and(|(_, res)| res.is_some()));
        if let Some(idx) = evict_idx
            && let Some(old_id) = ws.operation_order.remove(idx)
        {
            ws.operations.remove(&old_id);
        } else {
            return Err("busy");
        }
    }
    ws.operations.insert(id.into(), (signature, None));
    ws.operation_order.push_back(id.into());
    Ok(None)
}

pub(super) fn finish_operation(workspace: &Mutex<Workspace>, id: &str, result: &RpcResult) {
    let mut ws = workspace.lock().unwrap();
    if result == &Err("busy") {
        ws.operations.remove(id);
        ws.operation_order.retain(|k| k != id);
    } else if let Some(entry) = ws.operations.get_mut(id) {
        entry.1 = Some(result.clone());
    }
}

/// 校验并返回已检查且未过期的候选产物（供 M3 隔离预览使用）。
pub(super) fn load_checked_candidate(
    svc: &Service,
    workspace: &Mutex<Workspace>,
    draft_id: &str,
    revision: &str,
) -> Result<CheckedCandidate, &'static str> {
    let draft = workspace
        .lock()
        .unwrap()
        .drafts
        .get(draft_id)
        .cloned()
        .ok_or("target_unavailable")?;
    let draft = draft.try_lock().map_err(|_| "busy")?;
    let status = draft.status(svc);
    if status["status"] == "stale" {
        return Err("stale");
    }
    if status["status"] != "checked" || status["revision"].as_str() != Some(revision) {
        return Err("stale");
    }
    let Some((dir, hashes_map)) = &draft.candidate else {
        return Err("stale");
    };
    if !dir.matches(hashes_map) {
        return Err("stale");
    }
    let js_bytes = read(&dir.path.join("bundle.js"), 16 * 1024 * 1024).map_err(|_| "stale")?;
    let js_code = String::from_utf8(js_bytes).map_err(|_| "stale")?;
    let harness_code = if hashes_map.contains_key("harness.js") {
        let bytes = read(&dir.path.join("harness.js"), 16 * 1024 * 1024).map_err(|_| "stale")?;
        Some(String::from_utf8(bytes).map_err(|_| "stale")?)
    } else {
        None
    };
    let integrity_bytes =
        read(&dir.path.join("integrity.json"), 1024 * 1024).map_err(|_| "stale")?;
    let integrity: Value = serde_json::from_slice(&integrity_bytes).map_err(|_| "stale")?;
    Ok(CheckedCandidate {
        mod_key: draft.name.clone(),
        js_code,
        harness_code,
        declared_caps: integrity["declaredCaps"].clone(),
    })
}

pub(super) struct ActivationCandidate {
    pub(super) mod_key: String,
    pub(super) revision: String,
    pub(super) digest: String,
    pub(super) layout_name: String,
    pub(super) manifest_file: String,
    pub(super) mod_json: Vec<u8>,
    pub(super) index_tsx: Vec<u8>,
    pub(super) layout_json: Vec<u8>,
    pub(super) declared_caps: Value,
    pub(super) permission_version: Option<String>,
}

/// 校验并返回已检查且未过期的完整候选包（供 M5 受信任启用确认与发布前复核使用）。
pub(super) fn load_activation_candidate(
    svc: &Service,
    workspace: &Mutex<Workspace>,
    draft_id: &str,
    revision: &str,
) -> Result<ActivationCandidate, &'static str> {
    let draft = workspace
        .lock()
        .unwrap()
        .drafts
        .get(draft_id)
        .cloned()
        .ok_or("target_unavailable")?;
    let draft = draft.try_lock().map_err(|_| "busy")?;
    let base = baseline(&svc.ctx, &draft.name, svc.public.lock().unwrap().as_deref())
        .map_err(|_| "base_changed")?;
    if base.digest != draft.meta["baseDigest"] {
        return Err("base_changed");
    }
    let status = draft.status(svc);
    if status["status"] != "checked" || status["revision"].as_str() != Some(revision) {
        return Err("stale");
    }
    let Some((dir, hashes_map)) = &draft.candidate else {
        return Err("stale");
    };
    if !dir.matches(hashes_map) {
        return Err("stale");
    }
    let is_extension = hashes_map.contains_key("extension.json");
    let manifest_file = if is_extension {
        "extension.json"
    } else {
        "mod.json"
    };
    let mod_json = read(&dir.path.join(manifest_file), 16 * 1024).map_err(|_| "stale")?;
    let index_tsx = read(&dir.path.join("index.tsx"), 256 * 1024).map_err(|_| "stale")?;
    let layout_json = read(&dir.path.join("layout.json"), 1024 * 1024).map_err(|_| "stale")?;
    let integrity_bytes =
        read(&dir.path.join("integrity.json"), 1024 * 1024).map_err(|_| "stale")?;
    let integrity: Value = serde_json::from_slice(&integrity_bytes).map_err(|_| "stale")?;
    let layout_doc: LayoutDocument =
        serde_json::from_slice(&layout_json).map_err(|_| "base_changed")?;
    if layout_doc.validate().is_err() {
        return Err("base_changed");
    }
    let (caps, permission_version) = if is_extension {
        let caps = draft::extension::validate_manifest(&draft.name, &mod_json)
            .map_err(|_| "stale")?;
        let src = std::str::from_utf8(&index_tsx).map_err(|_| "stale")?;
        draft::extension::validate_source(src).map_err(|_| "stale")?;
        let perm = caps["permissionVersion"]
            .as_str()
            .ok_or("stale")?
            .to_owned();
        if integrity["permissionVersion"].as_str() != Some(perm.as_str()) {
            return Err("stale");
        }
        (caps, Some(perm))
    } else {
        let caps = draft::validate_manifest(&draft.name, &mod_json).map_err(|_| "stale")?;
        if caps != integrity["declaredCaps"] {
            return Err("stale");
        }
        (caps, None)
    };
    Ok(ActivationCandidate {
        mod_key: draft.name.clone(),
        revision: revision.to_owned(),
        digest: digest(&integrity_bytes),
        layout_name: layout_doc.name,
        manifest_file: manifest_file.to_owned(),
        mod_json,
        index_tsx,
        layout_json,
        declared_caps: caps,
        permission_version,
    })
}

/// 复核草稿与候选产物是否仍与指定 `revision` 一致且未过期（不读回 bundle 正文）。
pub(super) fn is_candidate_fresh(
    svc: &Service,
    workspace: &Mutex<Workspace>,
    draft_id: &str,
    revision: &str,
) -> bool {
    let Some(draft) = workspace.lock().unwrap().drafts.get(draft_id).cloned() else {
        return false;
    };
    let Ok(draft) = draft.try_lock() else {
        return false;
    };
    let status = draft.status(svc);
    status["status"] == "checked" && status["revision"].as_str() == Some(revision)
}

struct Draft {
    name: String,
    tree: Tree,
    meta: Value,
    result: Value,
    inputs: Option<BTreeMap<String, String>>,
    candidate: Option<(Tree, BTreeMap<String, String>)>,
}

struct Baseline {
    digest: String,
    layout: Vec<u8>,
    state: PathBuf,
    cache: PathBuf,
}

fn references(node: &LayoutNode, installed: &HashSet<String>) -> bool {
    use LayoutNode::*;
    match node {
        Block { content, .. } => content.mod_name().is_none_or(|key| installed.contains(key)),
        PanelSlot { profiles, .. } => profiles
            .values()
            .flat_map(|p| p.panels.iter())
            .all(|pref| installed.contains(&pref.mod_name)),
        Row { children, .. } | Column { children, .. } | Stack { children, .. } => {
            children.iter().all(|child| references(child, installed))
        }
    }
}

fn canonical(mut value: Value) -> Result<Vec<u8>> {
    value.sort_all_objects();
    Ok(serde_json::to_vec(&value)?)
}

// 同时核对内存中最后一次成功加载的布局和磁盘，不能把 last_good 当成磁盘基线。
fn baseline(ctx: &DevContext, name: &str, public: Option<&Path>) -> Result<Baseline> {
    let (authored, effective, options, layouts) = {
        let shell = ctx.shell.lock().unwrap();
        ensure!(shell.last_error.is_none() && shell.active_layout_name == "main");
        (
            shell.active_layout().clone(),
            shell.effective_layout(),
            shell.active_option_values(),
            shell.layouts.keys().cloned().collect::<Vec<_>>(),
        )
    };
    let layout = draft::derive_layout(&authored, &effective, name, SLOT)?;
    let config = ctx.config_dir.canonicalize()?;
    let mods = ctx.user_mods_dir.canonicalize()?;
    let frame = ctx.user_frame_dir.canonicalize()?;
    let state = ctx.state_dir.canonicalize()?;
    let cache = ctx.cache_dir.canonicalize()?;
    let mut protected = vec![config.clone(), mods.clone(), frame.clone()];
    if let Some(dir) = public {
        protected.push(dir.canonicalize()?);
    }
    for root in [state.join("devtools"), cache.join("devtools")] {
        ensure!(
            protected
                .iter()
                .all(|p| !root.starts_with(p) && !p.starts_with(&root))
        );
    }
    let tmp = std::env::temp_dir().canonicalize()?;
    ensure!(protected.iter().all(|p| !tmp.starts_with(p)));
    let layouts_dir = config.join("layouts");
    let raw = read(&layouts_dir.join("main.json"), 1024 * 1024)?;
    let disk: LayoutDocument = serde_json::from_slice(&raw)?;
    ensure!(json!(disk) == json!(authored));
    ensure!(!layouts.iter().any(|l| l.eq_ignore_ascii_case(&layout.name)));
    for path in [
        mods.join(name),
        layouts_dir.join(format!("{}.json", layout.name)),
    ] {
        ensure!(
            matches!(path.symlink_metadata(), Err(err) if err.kind()==std::io::ErrorKind::NotFound)
        );
    }
    let mut installed = HashSet::from([name.to_owned()]);
    let expected_id = format!("mod.local.{name}");
    let uses_extensions = ctx.uses_extensions();
    for (root, prefix) in [(&mods, ""), (&frame, "frame/")] {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let key = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid key"))?;
            if key.starts_with('.') {
                continue;
            }
            ensure!(!entry.file_type()?.is_symlink());
            if !entry.file_type()?.is_dir() {
                continue;
            }
            ensure!(!key.eq_ignore_ascii_case(name));
            let manifest_path = if uses_extensions && entry.path().join("extension.json").is_file() {
                entry.path().join("extension.json")
            } else {
                entry.path().join("mod.json")
            };
            let manifest: Value = serde_json::from_slice(&read(&manifest_path, 65536)?)?;
            ensure!(
                manifest["id"]
                    .as_str()
                    .is_some_and(|id| !id.eq_ignore_ascii_case(&expected_id))
            );
            installed.insert(format!("{prefix}{key}"));
        }
    }
    ensure!(
        references(&layout.root, &installed)
            && layout.floating.iter().all(|f| f
                .content
                .mod_name()
                .is_some_and(|key| installed.contains(key)))
    );
    let declarations = read(&config.join("ewe.d.ts"), 1024 * 1024)?;
    ensure!(declarations == sdk::ewe_type_declarations().as_bytes());
    let mut sdk_hash = blake3::Hasher::new();
    sdk_hash.update(&declarations);
    for module in sdk::BUILTIN_SUBMODULES {
        for file in module.files {
            sdk_hash
                .update(file.rel_path.as_bytes())
                .update(file.content.as_bytes());
        }
    }
    let base = json!({"config":config,"main":digest(&raw),"options":options,"effective":effective,
        "sdk":sdk_hash.finalize().to_hex().as_str(),"host":env!("CARGO_PKG_VERSION"),
        "runtime":format!("nsh-platform-web@{}/browser", crate::preview_worker::NSH_WEB_VERSION),"scenario":draft::SCENARIO});
    Ok(Baseline {
        digest: digest(&canonical(base)?),
        layout: canonical(json!(layout))?,
        state,
        cache,
    })
}

// 与 Web 资源路由保持同样的搜索优先级。只读现有产物，不触发运行时构建。
// 按 `(path, len, mtime)` 缓存单文件 BLAKE3 摘要，避免调试期 ~100MB nsh.wasm 在高频状态轮询中阻塞数秒。
fn runtime_digest(svc: &Service) -> Result<String> {
    use std::sync::OnceLock;
    use std::time::SystemTime;
    type FileDigestCache = Mutex<HashMap<PathBuf, (u64, SystemTime, [u8; 32])>>;
    static CACHE: OnceLock<FileDigestCache> = OnceLock::new();

    let runtime = svc
        .web_runtime()
        .ok_or_else(|| anyhow::anyhow!("web runtime unavailable"))?;
    let public = svc.public.lock().unwrap().clone();
    let roots = runtime.runtime_search_dirs(&svc.ctx.cache_dir, public.as_deref());
    let mut hash = blake3::Hasher::new();
    let mut names = vec!["nsh.wasm".to_owned(), "nsh.js".to_owned()];
    names.extend(
        runtime
            .browser_js_files()
            .iter()
            .map(|f| format!("browser/{f}")),
    );
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    for name in names {
        let path = roots
            .iter()
            .find_map(|root| {
                let path = root.join(&name);
                if path.is_file() {
                    Some(path)
                } else if name == "nsh.wasm" && root.join("nsh.wasm.gz").is_file() {
                    Some(root.join("nsh.wasm.gz"))
                } else {
                    None
                }
            })
            .ok_or_else(|| anyhow::anyhow!("runtime not ready"))?;
        let meta = fs::metadata(&path)?;
        let len = meta.len();
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let canon = path.canonicalize().unwrap_or(path);
        let cached = cache
            .lock()
            .unwrap()
            .get(&canon)
            .filter(|(l, m, _)| *l == len && *m == mtime)
            .map(|(_, _, d)| *d);
        let file_digest = if let Some(d) = cached {
            d
        } else {
            let mut asset = blake3::Hasher::new();
            asset.update_reader(File::open(&canon)?)?;
            let d = *asset.finalize().as_bytes();
            cache.lock().unwrap().insert(canon, (len, mtime, d));
            d
        };
        hash.update(name.as_bytes()).update(&file_digest);
    }
    Ok(hash.finalize().to_hex().to_string())
}

fn failure(phase: &str, file: &str, message: &str) -> Value {
    json!({"status":"failed","revision":null,"diagnostics":[{"phase":phase,"severity":"error","file":file,"message":message}]})
}

impl Draft {
    fn create(
        base: Baseline,
        name: &str,
        view: &str,
        id: &str,
        uses_extensions: bool,
    ) -> Result<Self> {
        let root = files::private_root(&base.state, "drafts")?;
        let tree = Tree::new(root.join(id))?;
        let work = tree.path.join("work").join(name);
        let skills_root = tree.path.join("skills");
        let skill = skills_root.join(PRIMARY_SKILL).join("SKILL.md");
        let sdk_path = tree.path.join("ewe.d.ts");
        let meta = json!({"draftId":id,"viewId":view,"blockId":SLOT,"modKey":name,"workDir":work,
            "baseDigest":base.digest,"scenario":draft::SCENARIO,"skill":skill,"skills":skill_names(),"sdk":sdk_path});
        let template_files = if uses_extensions {
            draft::extension::template(name)
        } else {
            draft::template(name)
        };
        let write = || -> Result<()> {
            files::mkdir(&tree.path.join("work"))?;
            files::mkdir(&work)?;
            for (file, data) in template_files {
                write_new(&work.join(file), &data, true)?;
            }
            write_new(&sdk_path, sdk::ewe_type_declarations().as_bytes(), false)?;
            files::mkdir(&skills_root)?;
            for (skill_name, content) in SKILLS {
                let dir = skills_root.join(skill_name);
                files::mkdir(&dir)?;
                write_new(&dir.join("SKILL.md"), content, false)?;
            }
            write_new(
                &tree.path.join("meta.json"),
                &serde_json::to_vec(&meta)?,
                false,
            )
        };
        if let Err(err) = write() {
            let _ = tree.discard();
            return Err(err);
        }
        Ok(Self {
            name: name.into(),
            tree,
            meta,
            result: json!({"status":"editing"}),
            inputs: None,
            candidate: None,
        })
    }

    fn report(&self) -> Value {
        let mut info = self.meta.clone();
        info.as_object_mut()
            .unwrap()
            .extend(self.result.as_object().unwrap().clone());
        info
    }

    fn status(&self, svc: &Service) -> Value {
        let mut info = self.report();
        let stale = !self.same_base(svc)
            || self.inputs.as_ref().is_some_and(|h| {
                !self
                    .tree
                    .snapshot(&self.name)
                    .is_ok_and(|f| &hashes(&f) == h)
            })
            || self.candidate.as_ref().is_some_and(|(dir, h)| {
                !dir.matches(h)
                    || !runtime_digest(svc).is_ok_and(|hash| hash == self.result["runtimeDigest"])
            });
        if stale {
            info["status"] = json!("stale");
            info["revision"] = Value::Null;
            info.as_object_mut().unwrap().remove("digest");
        }
        info
    }

    fn same_base(&self, svc: &Service) -> bool {
        baseline(&svc.ctx, &self.name, svc.public.lock().unwrap().as_deref())
            .is_ok_and(|b| b.digest == self.meta["baseDigest"])
    }

    fn clear_candidate(&mut self) -> Result<()> {
        if let Some((dir, _)) = &self.candidate
            && dir.path.try_exists()?
        {
            dir.discard()?;
        }
        self.candidate = None;
        Ok(())
    }

    fn check(&mut self, svc: &Service, authorized: &impl Fn() -> bool) -> RpcResult {
        self.clear_candidate().map_err(|_| "recovery_required")?;
        self.inputs = None;
        self.result = json!({"status":"stale","revision":null});
        let base = baseline(&svc.ctx, &self.name, svc.public.lock().unwrap().as_deref())
            .map_err(|_| "base_changed")?;
        if base.digest != self.meta["baseDigest"] {
            return Err("base_changed");
        }
        let Ok(files) = self.tree.snapshot(&self.name) else {
            self.result = failure(
                "snapshot",
                "work",
                "仅允许普通文件 mod.json (≤16 KiB) 和 index.tsx (≤256 KiB)，禁止链接、子目录或额外文件",
            );
            return Ok(self.report());
        };
        self.inputs = Some(hashes(&files));
        self.result = self.build(files, base, svc, authorized)?;
        Ok(self.report())
    }

    fn build(
        &mut self,
        mut files: Files,
        base: Baseline,
        svc: &Service,
        authorized: &impl Fn() -> bool,
    ) -> RpcResult {
        let is_extension = files.contains_key("extension.json");
        let (caps, permission_version, js_code, source_map, harness_code) = if is_extension {
            let caps = match draft::extension::validate_manifest(
                &self.name,
                &files["extension.json"],
            ) {
                Ok(c) => c,
                Err(err) => {
                    let msg = err.to_string();
                    let phase = if msg.contains("权限") || msg.contains("capabilities") {
                        "permission"
                    } else {
                        "manifest"
                    };
                    return Ok(failure(phase, "extension.json", &msg));
                }
            };
            let src = match std::str::from_utf8(&files["index.tsx"]) {
                Ok(s) => s,
                Err(_) => return Ok(failure("source", "index.tsx", "index.tsx 不是有效的 UTF-8")),
            };
            if let Err(err) = draft::extension::validate_source(src) {
                return Ok(failure("source", "index.tsx", &err.to_string()));
            }
            if self.tree.snapshot(&self.name).ok().as_ref() != Some(&files) {
                return Err("stale");
            }
            let (bundled, harness) = match tokio::runtime::Handle::current().block_on(async {
                let mut builder = ExtensionBuilder::default();
                let ext = builder.extension_draft(&self.name, &files).await?;
                let harness = builder.preview_harness().await?;
                Ok::<_, anyhow::Error>((ext, harness))
            }) {
                Ok(pair) => pair,
                Err(err) => {
                    return Ok(failure("bundle", "index.tsx", &err.to_string()));
                }
            };
            let perm = caps["permissionVersion"]
                .as_str()
                .unwrap_or(ewe_shell::mods::extensions::PERMISSION_VERSION)
                .to_owned();
            (
                caps,
                Some(perm),
                bundled.code.clone(),
                bundled.source_map.clone(),
                Some(harness.code.clone()),
            )
        } else {
            let caps = match draft::validate_manifest(&self.name, &files["mod.json"]) {
                Ok(caps) => caps,
                Err(err) => {
                    let msg = err.to_string();
                    let phase = if msg.contains("权限") || msg.contains("capabilities") {
                        "permission"
                    } else {
                        "manifest"
                    };
                    return Ok(failure(phase, "mod.json", &msg));
                }
            };
            if self.tree.snapshot(&self.name).ok().as_ref() != Some(&files) {
                return Err("stale");
            }
            let bundled = match tokio::runtime::Handle::current()
                .block_on(bundle_draft(&self.name, &files))
            {
                Ok(bundle) => bundle,
                Err(err) => {
                    return Ok(failure("bundle", "index.tsx", &err.to_string()));
                }
            };
            if bundled.declared_caps != caps {
                return Ok(failure(
                    "permission",
                    "mod.json",
                    "构建产物权限与允许的声明不一致",
                ));
            }
            (caps, None, bundled.js_code, bundled.source_map, None)
        };
        if !authorized() {
            return Err("denied");
        }
        if !self.same_base(svc) {
            return Err("base_changed");
        }
        if self.tree.snapshot(&self.name).ok().as_ref() != Some(&files) {
            return Err("stale");
        }
        files.insert("layout.json".into(), base.layout);
        files.insert("bundle.js".into(), js_code.into_bytes());
        if let Some(map) = source_map {
            files.insert("bundle.js.map".into(), map.into_bytes());
        }
        if let Some(harness) = harness_code {
            files.insert("harness.js".into(), harness.into_bytes());
        }
        let revision = Ulid::new().to_string();
        let runtime = runtime_digest(svc).map_err(|_| "runtime_not_ready")?;
        let mut manifest = json!({
            "revision": revision,
            "draftId": self.meta["draftId"],
            "baseDigest": base.digest,
            "runtime": runtime,
            "declaredCaps": caps,
            "files": hashes(&files),
            "algorithm": "BLAKE3",
            "target": "web"
        });
        if let Some(perm) = &permission_version {
            manifest["permissionVersion"] = json!(perm);
            manifest["manifestFile"] = json!("extension.json");
        }
        let bytes = canonical(manifest).map_err(|_| "recovery_required")?;
        let hash = digest(&bytes);
        files.insert("integrity.json".into(), bytes);
        if !authorized() {
            return Err("denied");
        }
        let root = files::private_root(&base.cache, "candidates").map_err(|_| "denied")?;
        let dir = Tree::new(root.join(&revision)).map_err(|_| "recovery_required")?;
        for (name, data) in &files {
            if data.len() > 16 * 1024 * 1024
                || write_new(&dir.path.join(name), data, false).is_err()
            {
                let _ = dir.discard();
                return Err("recovery_required");
            }
        }
        if !authorized()
            || !self.same_base(svc)
            || !self
                .tree
                .snapshot(&self.name)
                .is_ok_and(|input| Some(hashes(&input)) == self.inputs)
        {
            dir.discard().map_err(|_| "recovery_required")?;
            return Err("stale");
        }
        self.candidate = Some((dir, hashes(&files)));
        Ok(
            json!({"status":"checked","revision":revision,"digest":hash,"runtimeDigest":runtime,"diagnostics":[],"typeChecked":false,"mounted":false}),
        )
    }
}

impl Service {
    pub(super) fn draft(
        &self,
        view: &str,
        token: Option<&str>,
        method: &str,
        p: &Value,
    ) -> RpcResult {
        let expected = match method {
            "dev.draft.create" => &["viewId", "operationId", "modKey", "blockId"][..],
            "dev.draft.status" => &["viewId", "draftId"],
            "dev.build.check" | "dev.draft.discard" => &["viewId", "operationId", "draftId"],
            _ => return Err("unsupported"),
        };
        if p.as_object().is_none_or(|obj| {
            obj.len() != expected.len() || !expected.iter().all(|k| p[*k].is_string())
        }) {
            return Err("invalid_params");
        }
        let workspace = {
            let ctl = self.control.lock().unwrap();
            let grant = ctl.grant(view, token, std::time::Instant::now())?;
            if !is_draft_slot(&grant.block) {
                return Err("denied");
            }
            grant.workspace.clone().ok_or("denied")?
        };
        let authorized = || {
            let connected = self.obs.lock().unwrap().connected(view);
            connected
                && self
                    .control
                    .lock()
                    .unwrap()
                    .grant(view, token, std::time::Instant::now())
                    .is_ok()
        };
        if !authorized() {
            return Err("denied");
        }
        let op_guard = if method == "dev.draft.status" {
            None
        } else {
            let id = p["operationId"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .ok_or("invalid_params")?;
            let signature = operation_signature(method, p)?;
            match begin_operation_guard(&workspace, id, signature)? {
                OperationStart::Replay(prior) => return prior,
                OperationStart::Started(guard) => Some(guard),
            }
        };
        let result = self.run_draft(&workspace, view, method, p, &authorized);
        if !authorized() {
            if let Some(guard) = op_guard {
                guard.cancel();
            }
            return Err("denied");
        }
        if let Some(guard) = op_guard {
            guard.finish(&result);
        }
        result
    }

    fn run_draft(
        &self,
        workspace: &Mutex<Workspace>,
        view: &str,
        method: &str,
        p: &Value,
        authorized: &impl Fn() -> bool,
    ) -> RpcResult {
        let (event, result) = if method == "dev.draft.create" {
            let name = p["modKey"].as_str().ok_or("invalid_params")?;
            if p["blockId"] != SLOT && p["blockId"] != "panel-toolbox" {
                return Err("denied");
            }
            draft::validate_name(name).map_err(|_| "invalid_params")?;
            let Ok(base) = baseline(&self.ctx, name, self.public.lock().unwrap().as_deref()) else {
                return Ok(failure(
                    "layout",
                    "layouts/main.json",
                    "请检查活动布局、默认右栏、Mod 或布局重名、SDK 与开发目录隔离",
                ));
            };
            if !authorized() {
                return Err("denied");
            }
            let id = Ulid::new().to_string();
            let draft = Draft::create(base, name, view, &id, self.ctx.uses_extensions())
                .map_err(|_| "recovery_required")?;
            let report = draft.report();
            workspace
                .lock()
                .unwrap()
                .drafts
                .insert(id, Arc::new(Mutex::new(draft)));
            ("draft.created", report)
        } else {
            let id = p["draftId"].as_str().ok_or("invalid_params")?;
            let draft = workspace
                .lock()
                .unwrap()
                .drafts
                .get(id)
                .cloned()
                .ok_or("target_unavailable")?;
            let mut draft = draft.try_lock().map_err(|_| "busy")?;
            if !workspace.lock().unwrap().drafts.contains_key(id) {
                return Err("target_unavailable");
            }
            match method {
                "dev.draft.status" => return Ok(draft.status(self)),
                "dev.draft.discard" => {
                    self.previews.close_for_draft(view, id);
                    draft
                        .clear_candidate()
                        .and_then(|_| draft.tree.discard())
                        .map_err(|_| "recovery_required")?;
                    workspace.lock().unwrap().drafts.remove(id);
                    (
                        "draft.discarded",
                        json!({"draftId":id,"status":"discarded"}),
                    )
                }
                "dev.build.check" => {
                    let result = draft.check(self, authorized)?;
                    (
                        if result["status"] == "checked" {
                            "draft.checked"
                        } else {
                            "draft.failed"
                        },
                        result,
                    )
                }
                _ => return Err("unsupported"),
            }
        };
        self.obs
            .lock()
            .unwrap()
            .draft_event(view, SLOT, SLOT, event, result["revision"].as_str());
        Ok(result)
    }
}

#[cfg(test)]
mod op_tests {
    use super::*;

    #[test]
    fn operations_evicts_completed_entries_after_cap() {
        let ws = Mutex::new(Workspace::default());
        for i in 0..260 {
            let id = format!("op-{i}");
            let sig = format!("sig-{i}");
            assert!(begin_operation(&ws, &id, sig).unwrap().is_none());
            finish_operation(&ws, &id, &Ok(json!({ "i": i })));
        }
        assert!(ws.lock().unwrap().operations.len() <= 256);
    }

    #[test]
    fn operation_guard_clears_unfinished_entry_on_drop_and_preserves_finished() {
        let ws = Arc::new(Mutex::new(Workspace::default()));

        // 连续取消超过 256 次，Drop 守卫必须释放 None 占位，绝不会占满操作表或卡死 busy
        for i in 0..300 {
            let id = format!("cancel-op-{i}");
            let sig = format!("sig-{i}");
            let guard = match begin_operation_guard(&ws, &id, sig).unwrap() {
                OperationStart::Started(g) => g,
                OperationStart::Replay(_) => panic!("unexpected replay"),
            };
            assert!(ws.lock().unwrap().operations.contains_key(&id));
            drop(guard);
            assert!(!ws.lock().unwrap().operations.contains_key(&id));
        }
        assert!(ws.lock().unwrap().operations.is_empty());
        assert!(ws.lock().unwrap().operation_order.is_empty());

        // 同一个 operationId 被取消后应可立即重试，且 finish 后支持幂等重放
        {
            let guard = match begin_operation_guard(&ws, "retry-op", "sig-r".into()).unwrap() {
                OperationStart::Started(g) => g,
                OperationStart::Replay(_) => panic!("unexpected replay"),
            };
            // 进行中时同 ID 返回 busy
            match begin_operation_guard(&ws, "retry-op", "sig-r".into()).unwrap() {
                OperationStart::Replay(Err("busy")) => {}
                _ => panic!("expected in-flight operation to return busy"),
            }
            drop(guard);
        }
        let guard = match begin_operation_guard(&ws, "retry-op", "sig-r".into()).unwrap() {
            OperationStart::Started(g) => g,
            OperationStart::Replay(_) => panic!("cancelled op must be cleared for retry"),
        };
        guard.finish(&Ok(json!({ "ok": true })));

        match begin_operation_guard(&ws, "retry-op", "sig-r".into()).unwrap() {
            OperationStart::Replay(Ok(val)) => assert_eq!(val["ok"], true),
            _ => panic!("finished op should replay cached result"),
        }
    }
}
