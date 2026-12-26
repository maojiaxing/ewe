//! M5：受信任确认、新增式启用事务、正式复核、失败回退与中断恢复（见 docs/designs/devtools_design.md §9）。
//!
//! 信任边界：
//! - 没有面向 Agent/CLI 的批准命令：CLI 仅能提交 `dev.activation.request`（待确认提案），
//!   实际批准/拒绝/撤销仅在受信任宿主交互终端（或由同一进程持有的已认证确认通道）触发；
//! - 发布前按规范化配置根获取独占文件锁，再次核对候选摘要、权限、基线与目标路径不存在（绝不覆盖已有文件）；
//! - 关键阶段先落盘原子替换的 `activation.json`，完成后删除未决记录；
//! - 仅在仍选中本次派生布局时回退至原布局，仅删除可证明由本次创建、内容哈希未改且无其他引用的文件。

use crate::{
    drafts::{
        self,
        files::{digest, private_root, read},
    },
    inspect_socket as ipc,
    runtime_hooks::{DevContext, ModBuildHook},
    service::{RpcResult, Service},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use ewe_core::host::CommandInvocation;
use ewe_shell::layout::{LayoutDocument, LayoutNode};
#[cfg(unix)]
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
#[cfg(unix)]
use std::fs::OpenOptions;
use std::fs::{self, File};
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ulid::Ulid;

pub(super) const METHODS: &[&str] = &["dev.activation.request", "dev.activation.status"];

const VERIFY_MOUNT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(80);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ActivationStage {
    Prepared,
    ModPublished,
    LayoutPublished,
    Switching,
    Verifying,
    Completed,
    RolledBack,
    RecoveryRequired,
}

impl ActivationStage {
    fn has_published_mod(&self) -> bool {
        matches!(
            self,
            Self::ModPublished
                | Self::LayoutPublished
                | Self::Switching
                | Self::Verifying
                | Self::Completed
        )
    }

    fn has_published_layout(&self) -> bool {
        matches!(
            self,
            Self::LayoutPublished | Self::Switching | Self::Verifying | Self::Completed
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActivationRecord {
    pub operation_id: String,
    pub config_root: PathBuf,
    pub original_layout: String,
    pub mod_key: String,
    pub layout_name: String,
    pub mod_dir: PathBuf,
    pub layout_path: PathBuf,
    pub staging_dir: PathBuf,
    pub revision: String,
    pub candidate_digest: String,
    #[serde(default)]
    pub permission_version: Option<String>,
    #[serde(default)]
    pub manifest_file: Option<String>,
    pub file_digests: BTreeMap<String, String>,
    pub stage: ActivationStage,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone)]
pub(super) struct PendingProposal {
    pub code: String,
    pub view_id: String,
    pub workspace: Arc<Mutex<drafts::Workspace>>,
    pub draft_id: String,
    pub revision: String,
    pub digest: String,
    pub mod_key: String,
    pub layout_name: String,
    pub original_layout: String,
    pub declared_caps: Value,
    pub permission_version: Option<String>,
    pub created_at: Instant,
}

#[derive(Clone)]
struct CompletedActivation {
    operation_id: String,
    view_id: String,
    record: ActivationRecord,
}

const MAX_ACTIVATION_HISTORY: usize = 64;

#[derive(Default)]
pub(crate) struct ActivationHub {
    pending: Mutex<Option<PendingProposal>>,
    history: Mutex<HashMap<String, Value>>,
    history_order: Mutex<VecDeque<String>>,
    last_completed: Mutex<Option<CompletedActivation>>,
    #[cfg(feature = "test-hooks")]
    verify_timeout_override: Mutex<Option<Duration>>,
}

impl ActivationHub {
    fn verify_timeout(&self) -> Duration {
        #[cfg(feature = "test-hooks")]
        if let Some(d) = *self.verify_timeout_override.lock().unwrap() {
            return d;
        }
        VERIFY_MOUNT_TIMEOUT
    }

    #[cfg(feature = "test-hooks")]
    pub(crate) fn set_verify_timeout(&self, timeout: Duration) {
        *self.verify_timeout_override.lock().unwrap() = Some(timeout);
    }

    pub(super) fn pending_code(&self) -> Option<String> {
        self.pending
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.code.clone())
    }

    /// 供宿主可信外壳读取当前待确认的启用提案摘要（绝不暴露给普通 Mod 或 `frame/devtools`）。
    pub(super) fn pending_summary(&self) -> Option<Value> {
        let code = self.pending_code()?;
        self.status(&code)
    }

    pub(super) fn last_completed_summary(&self) -> Option<Value> {
        self.last_completed.lock().unwrap().as_ref().map(|c| {
            json!({
                "operationId": c.operation_id,
                "viewId": c.view_id,
                "modKey": c.record.mod_key,
                "layoutName": c.record.layout_name,
                "originalLayout": c.record.original_layout,
                "revision": c.record.revision,
            })
        })
    }

    pub(super) fn take_pending(&self, code: &str) -> Option<PendingProposal> {
        let mut guard = self.pending.lock().unwrap();
        if guard.as_ref().is_some_and(|p| p.code == code) {
            guard.take()
        } else {
            None
        }
    }

    pub(super) fn clear_pending(&self) {
        *self.pending.lock().unwrap() = None;
    }

    pub(super) fn record_status(&self, code: &str, status: Value) {
        let mut history = self.history.lock().unwrap();
        let mut order = self.history_order.lock().unwrap();
        if !history.contains_key(code) {
            while history.len() >= MAX_ACTIVATION_HISTORY {
                if let Some(oldest) = order.pop_front() {
                    history.remove(&oldest);
                } else {
                    break;
                }
            }
            order.push_back(code.to_owned());
        }
        history.insert(code.to_owned(), status);
    }

    pub(super) fn status(&self, code: &str) -> Option<Value> {
        self.history.lock().unwrap().get(code).cloned()
    }
}

/// 进程内/跨进程共享的配置根写锁（Unix：`flock(LOCK_EX | LOCK_NB)`；Windows：`LockFileEx` 独占非阻塞锁）。
pub(crate) struct ConfigLock {
    _file: File,
}

impl ConfigLock {
    pub(crate) fn try_acquire(state_dir: &Path, config_root: &Path) -> Result<Self> {
        let root = private_root(state_dir, "locks")?;
        let key = digest(config_root.to_string_lossy().as_bytes());
        let lock_path = root.join(format!("config-{}.lock", &key[..16]));
        #[cfg(unix)]
        let file = {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock_path)
                .with_context(|| format!("打开配置锁失败: {}", lock_path.display()))?;
            flock(&file, FlockOperation::NonBlockingLockExclusive)
                .map_err(|_| anyhow!("配置根目录已有其他启用或恢复操作正在进行"))?;
            file
        };
        #[cfg(windows)]
        let file = ipc::win::open_and_lock_exclusive_nb(&lock_path)
            .with_context(|| format!("获取配置锁失败: {}", lock_path.display()))?;
        Ok(Self { _file: file })
    }
}

pub fn record_path(state_dir: &Path) -> Result<PathBuf> {
    let dir = ipc::prepare(state_dir.join("devtools"), true)?;
    Ok(dir.join("activation.json"))
}

/// 原子持久化未决启用记录（同目录临时文件 + `sync_all` + 原子替换）。
pub(crate) fn write_record_atomic(state_dir: &Path, record: &ActivationRecord) -> Result<()> {
    let dst = record_path(state_dir)?;
    let tmp = dst.with_extension(format!("tmp.{}", Ulid::new()));
    let bytes = serde_json::to_vec_pretty(record)?;
    #[cfg(unix)]
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, &dst)?;
    }
    #[cfg(windows)]
    {
        ipc::win::write_new_file(&tmp, &bytes, true, true)?;
        if let Err(err) = ipc::win::replace_file_atomic(&tmp, &dst) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    }
    Ok(())
}

fn clear_record(state_dir: &Path) {
    if let Ok(path) = record_path(state_dir) {
        let _ = fs::remove_file(path);
    }
}

/// 扫描其他布局是否引用了指定 Mod（不包含正在检查/待移除的 `skip_layout_path`）。
fn mod_referenced_by_other_layouts(
    config_root: &Path,
    mod_key: &str,
    skip_layout_path: Option<&Path>,
) -> Result<bool> {
    fn node_refs(node: &LayoutNode, target: &str) -> bool {
        match node {
            LayoutNode::Block { content, .. } => content.mod_name() == Some(target),
            LayoutNode::PanelSlot { profiles, .. } => profiles
                .values()
                .flat_map(|p| p.panels.iter())
                .any(|pref| pref.mod_name == target),
            LayoutNode::Row { children, .. }
            | LayoutNode::Column { children, .. }
            | LayoutNode::Stack { children, .. } => children.iter().any(|c| node_refs(c, target)),
        }
    }
    let layouts_dir = config_root.join("layouts");
    if !layouts_dir.is_dir() {
        return Ok(false);
    }
    let skip_canon = skip_layout_path.and_then(|p| p.canonicalize().ok());
    for entry in fs::read_dir(&layouts_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Some(skip) = &skip_canon
            && path.canonicalize().ok().as_ref() == Some(skip)
        {
            continue;
        }
        let raw = fs::read_to_string(&path)?;
        let doc: LayoutDocument = serde_json::from_str(&raw)?;
        if node_refs(&doc.root, mod_key)
            || doc
                .floating
                .iter()
                .any(|f| f.content.mod_name() == Some(mod_key))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn file_matches_digest(path: &Path, expected_hex: &str, limit: usize) -> bool {
    read(path, limit).is_ok_and(|bytes| digest(&bytes) == expected_hex)
}

fn cleanup_staging_dir(staging_dir: &Path) {
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(staging_dir);
    }
}

/// 按 §9.2 / §9.3 与 `record.stage` 安全清理仅由本次已发布阶段创建、内容未改且无其他引用的产物。
/// 若文件被用户修改、归属不明或存在其他引用，则停止清理并返回 `Err`。
fn safe_cleanup_artifacts(record: &ActivationRecord) -> Result<()> {
    if record.stage == ActivationStage::RecoveryRequired {
        bail!("未决记录处于 recovery_required 状态，拒绝自动清理");
    }

    // 1. 清理同文件系统暂存目录（如存在）
    cleanup_staging_dir(&record.staging_dir);

    // 2. 仅在本次已发布派生布局后才校验并清理 layout.json，避免误删或因冲突文件卡死回滚
    if record.stage.has_published_layout() && record.layout_path.exists() {
        let Some(expected) = record.file_digests.get("layout.json") else {
            bail!("未决记录缺少 layout.json 摘要");
        };
        ensure!(
            file_matches_digest(&record.layout_path, expected, 1024 * 1024),
            "派生布局文件已被修改，拒绝自动删除"
        );
        fs::remove_file(&record.layout_path)?;
    }

    // 3. 仅在本次已发布新 Mod 后才检查引用并清理 mod_dir
    if record.stage.has_published_mod() && record.mod_dir.exists() {
        ensure!(
            !mod_referenced_by_other_layouts(&record.config_root, &record.mod_key, None)?,
            "新增 Mod 已被其他布局引用，保留目录"
        );
        let entries: Vec<_> = fs::read_dir(&record.mod_dir)?.collect::<std::io::Result<_>>()?;
        ensure!(
            entries.len() == 2,
            "新增 Mod 目录出现额外文件，拒绝自动删除"
        );
        let manifest_file = record.manifest_file.as_deref().unwrap_or("mod.json");
        for (file, limit) in [(manifest_file, 16 * 1024), ("index.tsx", 256 * 1024)] {
            let Some(expected) = record.file_digests.get(file) else {
                bail!("未决记录缺少 {file} 摘要");
            };
            let path = record.mod_dir.join(file);
            ensure!(
                file_matches_digest(&path, expected, limit),
                "新增 Mod 文件 {file} 已被用户修改，拒绝自动删除"
            );
        }
        fs::remove_dir_all(&record.mod_dir)?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryOutcome {
    None,
    Cleaned,
    RecoveryRequired(String),
    Busy,
}

/// 启动时（扫描用户布局与 Mod 前或接入 Web DevTools 时）检查并恢复未决启用记录（见 §9.3）。
pub fn recover_pending_activation(state_dir: &Path, config_dir: &Path) -> RecoveryOutcome {
    let Ok(path) = record_path(state_dir) else {
        return RecoveryOutcome::None;
    };
    if !path.exists() {
        return RecoveryOutcome::None;
    }
    let Ok(config_root) = config_dir.canonicalize() else {
        return RecoveryOutcome::RecoveryRequired("配置根目录不可解析".into());
    };
    let Ok(_lock) = ConfigLock::try_acquire(state_dir, &config_root) else {
        return RecoveryOutcome::Busy;
    };
    let Ok(raw) = fs::read(&path) else {
        return RecoveryOutcome::RecoveryRequired("无法读取 activation.json".into());
    };
    let Ok(record) = serde_json::from_slice::<ActivationRecord>(&raw) else {
        return RecoveryOutcome::RecoveryRequired("activation.json 已损坏，停止自动恢复".into());
    };
    if record.config_root != config_root {
        return RecoveryOutcome::RecoveryRequired(
            "activation.json 绑定的配置根目录与当前实例不匹配，停止自动恢复".into(),
        );
    }

    match record.stage {
        ActivationStage::Completed | ActivationStage::RolledBack | ActivationStage::Prepared => {
            cleanup_staging_dir(&record.staging_dir);
            let _ = fs::remove_file(&path);
            RecoveryOutcome::Cleaned
        }
        ActivationStage::ModPublished
        | ActivationStage::LayoutPublished
        | ActivationStage::Switching
        | ActivationStage::Verifying => match safe_cleanup_artifacts(&record) {
            Ok(()) => {
                let _ = fs::remove_file(&path);
                RecoveryOutcome::Cleaned
            }
            Err(err) => {
                let mut updated = record;
                updated.stage = ActivationStage::RecoveryRequired;
                updated.error = Some(err.to_string());
                let _ = write_record_atomic(state_dir, &updated);
                RecoveryOutcome::RecoveryRequired(err.to_string())
            }
        },
        ActivationStage::RecoveryRequired => RecoveryOutcome::RecoveryRequired(
            record
                .error
                .unwrap_or_else(|| "存在需要人工处理的未决启用记录".into()),
        ),
    }
}

/// 在目标配置目录内部（被正式监听器忽略的 `.staging-*` 目录）准备候选文件，再以不覆盖原语发布。
fn write_staging_files(staging_dir: &Path, candidate: &drafts::ActivationCandidate) -> Result<()> {
    drafts::files::mkdir(staging_dir)?;
    let mod_stage = staging_dir.join("mod");
    drafts::files::mkdir(&mod_stage)?;
    let write_staged = |path: &Path, bytes: &[u8]| -> Result<()> {
        #[cfg(unix)]
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .open(path)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            Ok(())
        }
        #[cfg(windows)]
        {
            ipc::win::write_new_file(path, bytes, true, false)
        }
    };
    for (name, bytes) in [
        (candidate.manifest_file.as_str(), &candidate.mod_json),
        ("index.tsx", &candidate.index_tsx),
    ] {
        write_staged(&mod_stage.join(name), bytes)?;
    }
    write_staged(&staging_dir.join("layout.json"), &candidate.layout_json)?;
    Ok(())
}

/// 不覆盖目标文件：使用 `hard_link` 原子创建新路径再删源链接（同文件系统保证原子且不覆写）。
fn publish_file_no_overwrite(src: &Path, dst: &Path) -> Result<()> {
    ensure!(
        matches!(dst.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "目标文件已存在，拒绝覆盖: {}",
        dst.display()
    );
    fs::hard_link(src, dst).with_context(|| format!("发布文件失败: {}", dst.display()))?;
    let _ = fs::remove_file(src);
    Ok(())
}

/// 不覆盖目标目录：检查目标目录不存在后以不覆盖原语移入（Unix `rename` / Windows `MoveFileExW(..., 0)`）。
fn publish_dir_no_overwrite(src: &Path, dst: &Path) -> Result<()> {
    ensure!(
        matches!(dst.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "目标目录已存在，拒绝覆盖: {}",
        dst.display()
    );
    #[cfg(unix)]
    fs::rename(src, dst).with_context(|| format!("发布目录失败: {}", dst.display()))?;
    #[cfg(windows)]
    ipc::win::move_no_overwrite(src, dst)
        .with_context(|| format!("发布目录失败: {}", dst.display()))?;
    Ok(())
}

impl Service {
    pub(super) fn activation(
        &self,
        view: &str,
        token: Option<&str>,
        method: &str,
        p: &Value,
    ) -> RpcResult {
        let workspace = {
            let ctl = self.control.lock().unwrap();
            let grant = ctl.grant(view, token, Instant::now())?;
            if !grant.preview || !drafts::is_draft_slot(&grant.block) {
                return Err("denied");
            }
            grant.workspace.clone().ok_or("denied")?
        };
        if !self.obs.lock().unwrap().connected(view) {
            return Err("target_unavailable");
        }
        match method {
            "dev.activation.request" => self.activation_request(&workspace, view, p),
            "dev.activation.status" => self.activation_status(view, p),
            _ => Err("unsupported"),
        }
    }

    fn activation_status(&self, view: &str, p: &Value) -> RpcResult {
        let obj = p.as_object().ok_or("invalid_params")?;
        if obj.len() != 2 || !p["viewId"].is_string() || !p["code"].is_string() {
            return Err("invalid_params");
        }
        let code = p["code"].as_str().ok_or("invalid_params")?;
        let status = self.activations.status(code).ok_or("target_unavailable")?;
        if status["viewId"].as_str() != Some(view) {
            return Err("target_unavailable");
        }
        Ok(status)
    }

    /// CLI 提交候选启用请求；绝不在此批准或写正式目录，只在宿主交互终端展示差异与权限并等待用户明确确认。
    fn activation_request(
        &self,
        workspace: &Arc<Mutex<drafts::Workspace>>,
        view: &str,
        p: &Value,
    ) -> RpcResult {
        let obj = p.as_object().ok_or("invalid_params")?;
        if obj.len() != 4
            || !p["viewId"].is_string()
            || !p["operationId"].is_string()
            || !p["draftId"].is_string()
            || !p["revision"].is_string()
        {
            return Err("invalid_params");
        }
        let op_id = p["operationId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 64)
            .ok_or("invalid_params")?;
        let sig = drafts::operation_signature("dev.activation.request", p)?;
        let op_guard = match drafts::begin_operation_guard(workspace, op_id, sig)? {
            drafts::OperationStart::Replay(prior) => return prior,
            drafts::OperationStart::Started(guard) => guard,
        };
        let result = self.activation_request_inner(workspace, view, p);
        op_guard.finish(&result);
        result
    }

    fn activation_request_inner(
        &self,
        workspace: &Arc<Mutex<drafts::Workspace>>,
        view: &str,
        p: &Value,
    ) -> RpcResult {
        let draft_id = p["draftId"].as_str().ok_or("invalid_params")?;
        let revision = p["revision"].as_str().ok_or("invalid_params")?;
        let candidate = drafts::load_activation_candidate(self, workspace, draft_id, revision)?;
        let passed_verify = self.verifies.latest_passed_for(view, draft_id, revision);
        let original_layout = self.ctx.shell.lock().unwrap().active_layout_name.clone();
        let code = Ulid::new().to_string()[18..].to_string();

        let proposal = PendingProposal {
            code: code.clone(),
            view_id: view.to_owned(),
            workspace: Arc::clone(workspace),
            draft_id: draft_id.to_owned(),
            revision: revision.to_owned(),
            digest: candidate.digest.clone(),
            mod_key: candidate.mod_key.clone(),
            layout_name: candidate.layout_name.clone(),
            original_layout: original_layout.clone(),
            declared_caps: candidate.declared_caps.clone(),
            permission_version: candidate.permission_version.clone(),
            created_at: Instant::now(),
        };

        {
            let mut pending = self.activations.pending.lock().unwrap();
            if pending
                .as_ref()
                .is_some_and(|p| p.created_at.elapsed() < Duration::from_secs(300))
            {
                return Err("busy");
            }
            *pending = Some(proposal);
        }

        let view_platform = self.view_platform(view);
        let unverified = passed_verify
            .as_ref()
            .and_then(|v| v.get("unverified"))
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!(["theme_readability", "external_browser_screenshot"]));
        let runtime_data_scope = if candidate.permission_version.is_some() {
            "单树完整业务权限（可读取全部业务状态并调用业务 API）"
        } else {
            "仅脱敏会话计数投影（不含会话正文、路径、终端或审批数据）与主题色"
        };
        let ext_dir_name = if self.ctx.uses_extensions() {
            "extensions"
        } else {
            "mods"
        };
        let manifest_rel = format!(
            "{ext_dir_name}/{}/{}",
            candidate.mod_key, candidate.manifest_file
        );
        let summary = json!({
            "code": code,
            "status": "pending_confirmation",
            "viewId": view,
            "platform": view_platform,
            "draftId": draft_id,
            "revision": revision,
            "digest": candidate.digest,
            "permissionVersion": candidate.permission_version,
            "modKey": candidate.mod_key,
            "layoutName": candidate.layout_name,
            "originalLayout": original_layout,
            "newFiles": [
                manifest_rel,
                format!("{ext_dir_name}/{}/index.tsx", candidate.mod_key),
                format!("layouts/{}.json", candidate.layout_name),
            ],
            "declaredCaps": candidate.declared_caps,
            "runtimeDataScope": runtime_data_scope,
            "verified": passed_verify.is_some(),
            "verifyRunId": passed_verify.as_ref().and_then(|v| v["runId"].as_str()),
            "verifyEvidenceSource": passed_verify.as_ref().and_then(|v| v["evidenceSource"].as_str()),
            "verifyArtifacts": passed_verify.as_ref().and_then(|v| v.get("artifacts")).cloned(),
            "unverified": unverified,
        });
        self.activations.record_status(&code, summary.clone());
        self.ctx.notify_state_changed();

        eprintln!(
            "[devtools] 正式启用确认请求 ({code})：\n  \
             目标实例={} / {}={view}\n  \
             新增扩展={} (revision={}, digest={})\n  \
             新增派生布局={}（原布局={}，不覆盖原文件）\n  \
             声明权限={}\n  \
             正式运行时可见数据：{runtime_data_scope}\n  \
             自动验收={}（未验证项：配色可读性人工确认）\n  \
             在宿主终端输入 `activate {code}` 确认启用，`reject {code}` 拒绝；启用后可输入 `rollback` 撤销。",
            self.id,
            view_platform,
            candidate.mod_key,
            revision,
            &candidate.digest[..12],
            candidate.layout_name,
            original_layout,
            candidate.declared_caps,
            if passed_verify.is_some() {
                "passed"
            } else {
                "未完成或未通过"
            },
        );
        Ok(summary)
    }

    /// 仅由宿主可信交互终端调用：用户显式输入 `activate <code>` 后执行新增式发布、切换与复核。
    pub(super) async fn confirm_activation_from_host_tty(
        self: &Arc<Self>,
        code: &str,
    ) -> Result<Value, &'static str> {
        let proposal = self
            .activations
            .take_pending(code)
            .ok_or("target_unavailable")?;
        let outcome = self.execute_activation(&proposal).await;
        let recorded = match &outcome {
            Ok(v) => v.clone(),
            Err(kind) => json!({
                "code": proposal.code,
                "viewId": proposal.view_id,
                "status": "failed",
                "error": kind,
                "modKey": proposal.mod_key,
                "layoutName": proposal.layout_name,
                "revision": proposal.revision,
            }),
        };
        self.activations.record_status(&proposal.code, recorded);
        outcome
    }

    pub(super) fn reject_activation_from_host_tty(&self, code: &str) -> bool {
        let Some(proposal) = self.activations.take_pending(code) else {
            return false;
        };
        self.activations.record_status(
            &proposal.code,
            json!({
                "code": proposal.code,
                "viewId": proposal.view_id,
                "status": "rejected",
                "modKey": proposal.mod_key,
                "layoutName": proposal.layout_name,
                "revision": proposal.revision,
            }),
        );
        true
    }

    /// 仅由宿主可信交互终端调用：用户主动撤销最近一次启用的新增 Mod 与派生布局。
    pub(super) fn rollback_last_from_host_tty(&self) -> Result<Value, &'static str> {
        let last = self
            .activations
            .last_completed
            .lock()
            .unwrap()
            .clone()
            .ok_or("target_unavailable")?;
        let _lock = ConfigLock::try_acquire(&self.ctx.state_dir, &last.record.config_root)
            .map_err(|_| "busy")?;
        let switched_back = rollback_switch_and_cleanup(
            &self.ctx,
            self.web_mods.lock().unwrap().as_ref(),
            self.desktop_mods.lock().unwrap().as_ref(),
            &last.record,
        )
        .map_err(|_| "recovery_required")?;
        *self.activations.last_completed.lock().unwrap() = None;
        self.obs.lock().unwrap().draft_event(
            &last.view_id,
            drafts::SLOT,
            drafts::SLOT,
            "activation.rolled_back",
            Some(&last.record.revision),
        );
        Ok(json!({
            "status": "rolled_back",
            "operationId": last.operation_id,
            "modKey": last.record.mod_key,
            "layoutName": last.record.layout_name,
            "switchedBack": switched_back,
        }))
    }

    async fn execute_activation(&self, proposal: &PendingProposal) -> Result<Value, &'static str> {
        // 1. 复核目标连接、授权（同时支持人类配对授权与 Agent 短期授权）和候选新鲜度，并取得配置根独占锁。
        let workspace = {
            let now = Instant::now();
            let ctl = self.control.lock().unwrap();
            let matches_grant = |g: &crate::service::Grant| {
                g.preview
                    && drafts::is_draft_slot(&g.block)
                    && now < g.expires
                    && g.workspace
                        .as_ref()
                        .is_some_and(|ws| Arc::ptr_eq(ws, &proposal.workspace))
            };
            let valid = ctl
                .grants
                .get(&proposal.view_id)
                .is_some_and(matches_grant)
                || ctl
                    .agent_grants
                    .values()
                    .any(|ag| ag.view_id == proposal.view_id && matches_grant(&ag.grant));
            if !valid {
                return Err("denied");
            }
            Arc::clone(&proposal.workspace)
        };
        if !self.obs.lock().unwrap().connected(&proposal.view_id) {
            return Err("target_unavailable");
        }
        let config_root = self
            .ctx
            .config_dir
            .canonicalize()
            .map_err(|_| "recovery_required")?;
        let _lock =
            ConfigLock::try_acquire(&self.ctx.state_dir, &config_root).map_err(|_| "busy")?;

        let candidate = drafts::load_activation_candidate(
            self,
            &workspace,
            &proposal.draft_id,
            &proposal.revision,
        )?;
        if candidate.digest != proposal.digest
            || candidate.declared_caps != proposal.declared_caps
            || candidate.permission_version != proposal.permission_version
        {
            return Err("base_changed");
        }

        let op_id = format!("act-{}", Ulid::new());
        let mods_root = self
            .ctx
            .user_mods_dir
            .canonicalize()
            .map_err(|_| "recovery_required")?;
        let layouts_root = config_root.join("layouts");
        let mod_dir = mods_root.join(&candidate.mod_key);
        let layout_path = layouts_root.join(format!("{}.json", candidate.layout_name));
        let staging_dir = mods_root.join(format!(".staging-{op_id}"));

        // 目标目录与布局文件必须仍不存在。
        if mod_dir.symlink_metadata().is_ok() || layout_path.symlink_metadata().is_ok() {
            return Err("base_changed");
        }

        let file_digests = BTreeMap::from([
            (candidate.manifest_file.clone(), digest(&candidate.mod_json)),
            ("index.tsx".into(), digest(&candidate.index_tsx)),
            ("layout.json".into(), digest(&candidate.layout_json)),
        ]);

        let mut record = ActivationRecord {
            operation_id: op_id.clone(),
            config_root: config_root.clone(),
            original_layout: proposal.original_layout.clone(),
            mod_key: candidate.mod_key.clone(),
            layout_name: candidate.layout_name.clone(),
            mod_dir: mod_dir.clone(),
            layout_path: layout_path.clone(),
            staging_dir: staging_dir.clone(),
            revision: candidate.revision.clone(),
            candidate_digest: candidate.digest.clone(),
            permission_version: candidate.permission_version.clone(),
            manifest_file: Some(candidate.manifest_file.clone()),
            file_digests,
            stage: ActivationStage::Prepared,
            error: None,
        };

        // 记录意图并在同文件系统暂存目录准备文件
        write_record_atomic(&self.ctx.state_dir, &record).map_err(|_| "recovery_required")?;
        if write_staging_files(&staging_dir, &candidate).is_err() {
            cleanup_staging_dir(&staging_dir);
            clear_record(&self.ctx.state_dir);
            return Err("recovery_required");
        }

        let active_conv_before =
            self.ctx.agents.lock().unwrap().active_state_json()["activeConversationId"]
                .as_str()
                .map(str::to_owned);

        // 2. 先发布新 Mod，按目标平台显式编译/签包并核对权限一致
        if publish_dir_no_overwrite(&staging_dir.join("mod"), &mod_dir).is_err() {
            cleanup_staging_dir(&staging_dir);
            clear_record(&self.ctx.state_dir);
            return Err("base_changed");
        }
        record.stage = ActivationStage::ModPublished;
        if write_record_atomic(&self.ctx.state_dir, &record).is_err() {
            return self.fail_and_rollback(&mut record, "recovery_required");
        }

        let target_is_web = self.is_web_view(&proposal.view_id);
        let compiled_revision: Option<String> = if target_is_web {
            let web_mods = self.web_mods.lock().unwrap().clone();
            if let Some(mods) = web_mods {
                match mods
                    .compile_and_verify(&candidate.mod_key, &candidate.declared_caps)
                    .await
                {
                    Ok(rev) => rev,
                    Err(_) => {
                        return self.fail_and_rollback(&mut record, "recovery_required");
                    }
                }
            } else {
                None
            }
        } else {
            let desktop_mods = self.desktop_mods.lock().unwrap().clone();
            let Some(mods) = desktop_mods else {
                return self.fail_and_rollback(&mut record, "unsupported");
            };
            match mods
                .compile_and_verify(&candidate.mod_key, &candidate.declared_caps)
                .await
            {
                Ok(rev) => rev,
                Err(_) => {
                    return self.fail_and_rollback(&mut record, "recovery_required");
                }
            }
        };

        // 3. 发布派生布局并显式加载到 ShellEngine
        if publish_file_no_overwrite(&staging_dir.join("layout.json"), &layout_path).is_err() {
            return self.fail_and_rollback(&mut record, "base_changed");
        }
        record.stage = ActivationStage::LayoutPublished;
        if write_record_atomic(&self.ctx.state_dir, &record).is_err() {
            return self.fail_and_rollback(&mut record, "recovery_required");
        }

        let verify_block = {
            let mut shell = self.ctx.shell.lock().unwrap();
            shell.reload_layout_file(&layout_path);
            if shell.last_error.is_some() || !shell.layouts.contains_key(&candidate.layout_name) {
                drop(shell);
                return self.fail_and_rollback(&mut record, "recovery_required");
            }
            if shell
                .layouts
                .get(&candidate.layout_name)
                .is_some_and(|doc| doc.find_panel_slot(drafts::SLOT).is_some())
            {
                format!("panel-{}", candidate.mod_key)
            } else {
                drafts::SLOT.to_owned()
            }
        };

        // 记录切换前的诊断游标与旧槽位 loadId，防止复用回退前遗留的旧挂载证据，
        // 并便于复核阶段立即捕获原生/Web 挂载或运行错误（含 record_mount_error）。
        let (diag_since, prev_load_id) = {
            let obs = self.obs.lock().unwrap();
            let since =
                obs.diagnostics(&proposal.view_id, &verify_block, &candidate.mod_key, 0)["next"]
                    .as_u64()
                    .unwrap_or(0);
            let prev = obs.inspect(&proposal.view_id, &verify_block, &candidate.mod_key)
                ["instance"]["loadId"]
                .as_u64();
            (since, prev)
        };

        // 4. 复用 layout.switch 切换派生布局
        record.stage = ActivationStage::Switching;
        if write_record_atomic(&self.ctx.state_dir, &record).is_err() {
            return self.fail_and_rollback(&mut record, "recovery_required");
        }
        {
            let mut shell = self.ctx.shell.lock().unwrap();
            if shell
                .dispatch_command(CommandInvocation {
                    name: "layout.switch".into(),
                    args: json!({"name": candidate.layout_name}),
                })
                .is_err()
            {
                drop(shell);
                return self.fail_and_rollback(&mut record, "recovery_required");
            }
            if verify_block != drafts::SLOT {
                let _ = shell.dispatch_command(CommandInvocation {
                    name: "workspace.panel.open".into(),
                    args: json!({
                        "slot": drafts::SLOT,
                        "panelId": candidate.mod_key,
                    }),
                });
            }
        }
        self.ctx.notify_state_changed();

        // 5. 正式窗口复核：等待目标 view 上对应槽位挂载新 Mod 且可见、无运行错误、活动会话未改变
        record.stage = ActivationStage::Verifying;
        if write_record_atomic(&self.ctx.state_dir, &record).is_err() {
            return self.fail_and_rollback(&mut record, "recovery_required");
        }
        let deadline = Instant::now() + self.activations.verify_timeout();
        let verified = loop {
            let (inspect, has_error_diag, connected) = {
                let obs = self.obs.lock().unwrap();
                let connected = obs.connected(&proposal.view_id);
                let inspect = obs.inspect(&proposal.view_id, &verify_block, &candidate.mod_key);
                let diags = obs.diagnostics(
                    &proposal.view_id,
                    &verify_block,
                    &candidate.mod_key,
                    diag_since,
                );
                let has_err = !diags["items"].as_array().is_none_or(Vec::is_empty);
                (inspect, has_err, connected)
            };
            if !connected {
                break Err("activation_target_disconnected");
            }
            let state = inspect["instance"]["state"].as_str().unwrap_or("unknown");
            let visible = inspect["instance"]["visible"].as_bool().unwrap_or(false);
            let mounted_rev = inspect["instance"]["mountedRevision"].as_str();
            let current_load_id = inspect["instance"]["loadId"].as_u64();
            let fresh_load =
                prev_load_id.is_none_or(|prev| current_load_id.is_some_and(|cur| cur > prev));
            let rev_ok = compiled_revision
                .as_deref()
                .is_none_or(|r| mounted_rev == Some(r));
            if has_error_diag || matches!(state, "error" | "runtime_error") {
                break Err("activation_mount_failed");
            }
            if state == "mounted" && visible && rev_ok && fresh_load {
                break Ok(inspect);
            }
            if Instant::now() >= deadline {
                break Err("activation_verify_timeout");
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        };

        let active_conv_after =
            self.ctx.agents.lock().unwrap().active_state_json()["activeConversationId"]
                .as_str()
                .map(str::to_owned);

        let Ok(live_inspect) = verified else {
            return self.fail_and_rollback(&mut record, "recovery_required");
        };
        if active_conv_before != active_conv_after {
            return self.fail_and_rollback(&mut record, "recovery_required");
        }

        // 6. 标记完成、清理暂存与未决记录
        record.stage = ActivationStage::Completed;
        let _ = write_record_atomic(&self.ctx.state_dir, &record);
        cleanup_staging_dir(&staging_dir);
        clear_record(&self.ctx.state_dir);

        *self.activations.last_completed.lock().unwrap() = Some(CompletedActivation {
            operation_id: op_id.clone(),
            view_id: proposal.view_id.clone(),
            record: record.clone(),
        });
        self.previews
            .close_for_draft(&proposal.view_id, &proposal.draft_id);
        self.obs.lock().unwrap().draft_event(
            &proposal.view_id,
            drafts::SLOT,
            drafts::SLOT,
            "activation.completed",
            Some(&candidate.revision),
        );

        Ok(json!({
            "code": proposal.code,
            "operationId": op_id,
            "status": "activated",
            "viewId": proposal.view_id,
            "platform": self.view_platform(&proposal.view_id),
            "modKey": candidate.mod_key,
            "layoutName": candidate.layout_name,
            "originalLayout": proposal.original_layout,
            "revision": candidate.revision,
            "digest": candidate.digest,
            "liveInspect": live_inspect,
        }))
    }

    fn fail_and_rollback(
        &self,
        record: &mut ActivationRecord,
        err_kind: &'static str,
    ) -> Result<Value, &'static str> {
        match rollback_switch_and_cleanup(
            &self.ctx,
            self.web_mods.lock().unwrap().as_ref(),
            self.desktop_mods.lock().unwrap().as_ref(),
            record,
        ) {
            Ok(_) => {
                record.stage = ActivationStage::RolledBack;
                let _ = write_record_atomic(&self.ctx.state_dir, record);
                clear_record(&self.ctx.state_dir);
                Err(err_kind)
            }
            Err(err) => {
                record.stage = ActivationStage::RecoveryRequired;
                record.error = Some(err.to_string());
                let _ = write_record_atomic(&self.ctx.state_dir, record);
                Err("recovery_required")
            }
        }
    }
}

/// 按实际已发布阶段（`record.stage`）执行回滚：
/// - 仅在已发布布局后切回原布局并从 `ShellEngine` 移除派生布局；
/// - 仅在已发布 Mod 后失效编译缓存；
/// - 最后按阶段清理归属明确且未修改的文件。
fn rollback_switch_and_cleanup(
    ctx: &DevContext,
    web_mods: Option<&Arc<dyn ModBuildHook>>,
    desktop_mods: Option<&Arc<dyn ModBuildHook>>,
    record: &ActivationRecord,
) -> Result<bool> {
    let mut switched_back = false;
    if record.stage.has_published_layout() {
        let mut shell = ctx.shell.lock().unwrap();
        if shell.active_layout_name == record.layout_name
            && shell.layouts.contains_key(&record.original_layout)
        {
            let _ = shell.dispatch_command(CommandInvocation {
                name: "workspace.panel.close".into(),
                args: json!({
                    "slot": drafts::SLOT,
                    "panelId": record.mod_key,
                }),
            });
            if shell
                .workspace_panels_snapshot(Some(drafts::SLOT))
                .open_tabs
                .is_empty()
            {
                let _ = shell.dispatch_command(CommandInvocation {
                    name: "workspace.panel.close".into(),
                    args: json!({ "slot": drafts::SLOT }),
                });
            }
            let _ = shell.dispatch_command(CommandInvocation {
                name: "layout.switch".into(),
                args: json!({"name": record.original_layout}),
            });
            switched_back = true;
        }
        shell.remove_layout(&record.layout_name);
    }
    if record.stage.has_published_mod() {
        if let Some(mods) = web_mods {
            mods.invalidate(&record.mod_key);
        }
        if let Some(mods) = desktop_mods {
            mods.invalidate(&record.mod_key);
        }
    }
    if record.stage.has_published_layout() || record.stage.has_published_mod() {
        ctx.notify_state_changed();
    }
    safe_cleanup_artifacts(record)?;
    Ok(switched_back)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("ewe-act-test-{}", Ulid::new()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn mk_record(root: &Path, stage: ActivationStage) -> ActivationRecord {
        let config_root = root.join("config");
        let mods_dir = config_root.join("mods");
        let layouts_dir = config_root.join("layouts");
        fs::create_dir_all(&mods_dir).unwrap();
        fs::create_dir_all(&layouts_dir).unwrap();
        let config_root = config_root.canonicalize().unwrap();
        let mod_dir = config_root.join("mods/session-stats");
        let layout_path = config_root.join("layouts/main-session-stats.json");
        let staging_dir = config_root.join("mods/.staging-act-1");

        let mod_json = br#"{"id":"mod.local.session-stats"}"#;
        let index_tsx = b"export default 1;";
        let layout_json = include_bytes!("../../../defaults/layouts/main.json");
        ActivationRecord {
            operation_id: "act-1".into(),
            config_root,
            original_layout: "main".into(),
            mod_key: "session-stats".into(),
            layout_name: "main-session-stats".into(),
            mod_dir,
            layout_path,
            staging_dir,
            revision: "r1".into(),
            candidate_digest: "d1".into(),
            permission_version: None,
            manifest_file: Some("mod.json".into()),
            file_digests: BTreeMap::from([
                ("mod.json".into(), digest(mod_json)),
                ("index.tsx".into(), digest(index_tsx)),
                ("layout.json".into(), digest(layout_json)),
            ]),
            stage,
            error: None,
        }
    }

    #[test]
    fn recovery_cleans_unmodified_partial_publish_and_preserves_user_edits() {
        let tmp = TempDir::new();
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let rec = mk_record(tmp.path(), ActivationStage::LayoutPublished);
        fs::create_dir_all(&rec.mod_dir).unwrap();
        fs::create_dir_all(&rec.staging_dir).unwrap();
        fs::write(
            rec.mod_dir.join("mod.json"),
            br#"{"id":"mod.local.session-stats"}"#,
        )
        .unwrap();
        fs::write(rec.mod_dir.join("index.tsx"), b"export default 1;").unwrap();
        fs::write(
            &rec.layout_path,
            include_bytes!("../../../defaults/layouts/main.json"),
        )
        .unwrap();
        write_record_atomic(&state_dir, &rec).unwrap();

        assert_eq!(
            recover_pending_activation(&state_dir, &rec.config_root),
            RecoveryOutcome::Cleaned
        );
        assert!(!rec.mod_dir.exists());
        assert!(!rec.layout_path.exists());
        assert!(!rec.staging_dir.exists());
        assert!(!record_path(&state_dir).unwrap().exists());

        // 若用户在中断后手动修改了文件，恢复必须停止并保留用户文件
        fs::create_dir_all(&rec.mod_dir).unwrap();
        fs::write(
            rec.mod_dir.join("mod.json"),
            br#"{"id":"mod.local.session-stats"}"#,
        )
        .unwrap();
        fs::write(rec.mod_dir.join("index.tsx"), b"// user edited").unwrap();
        write_record_atomic(&state_dir, &rec).unwrap();

        let outcome = recover_pending_activation(&state_dir, &rec.config_root);
        assert!(matches!(outcome, RecoveryOutcome::RecoveryRequired(_)));
        assert!(rec.mod_dir.join("index.tsx").exists());
    }

    #[test]
    fn recovery_supports_extension_json_and_preserves_user_edits() {
        let tmp = TempDir::new();
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let mut rec = mk_record(tmp.path(), ActivationStage::LayoutPublished);
        let ext_json = br#"{"id":"mod.local.session-stats","name":"session-stats","version":"0.1.0","entry":"index.tsx"}"#;
        let index_tsx = b"export default function Panel() { return null; }";
        let layout_json = include_bytes!("../../../defaults/layouts/main.json");
        rec.permission_version = Some(ewe_shell::mods::extensions::PERMISSION_VERSION.into());
        rec.manifest_file = Some("extension.json".into());
        rec.file_digests = BTreeMap::from([
            ("extension.json".into(), digest(ext_json)),
            ("index.tsx".into(), digest(index_tsx)),
            ("layout.json".into(), digest(layout_json)),
        ]);

        fs::create_dir_all(&rec.mod_dir).unwrap();
        fs::create_dir_all(&rec.staging_dir).unwrap();
        fs::write(rec.mod_dir.join("extension.json"), ext_json).unwrap();
        fs::write(rec.mod_dir.join("index.tsx"), index_tsx).unwrap();
        fs::write(&rec.layout_path, layout_json).unwrap();
        write_record_atomic(&state_dir, &rec).unwrap();

        assert_eq!(
            recover_pending_activation(&state_dir, &rec.config_root),
            RecoveryOutcome::Cleaned
        );
        assert!(!rec.mod_dir.exists());
        assert!(!rec.layout_path.exists());

        // Modified extension.json must never be auto-deleted
        fs::create_dir_all(&rec.mod_dir).unwrap();
        fs::write(rec.mod_dir.join("extension.json"), b"{\"edited\":true}").unwrap();
        fs::write(rec.mod_dir.join("index.tsx"), index_tsx).unwrap();
        write_record_atomic(&state_dir, &rec).unwrap();
        assert!(matches!(
            recover_pending_activation(&state_dir, &rec.config_root),
            RecoveryOutcome::RecoveryRequired(_)
        ));
        assert!(rec.mod_dir.join("extension.json").exists());
    }

    #[test]
    fn recovery_refuses_corrupt_record_or_mismatched_config_root() {
        let tmp = TempDir::new();
        let state_dir = tmp.path().join("state");
        let cfg_a = tmp.path().join("cfg-a");
        let cfg_b = tmp.path().join("cfg-b");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cfg_a).unwrap();
        fs::create_dir_all(&cfg_b).unwrap();

        let p = record_path(&state_dir).unwrap();
        fs::write(&p, "{corrupt").unwrap();
        assert!(matches!(
            recover_pending_activation(&state_dir, &cfg_a),
            RecoveryOutcome::RecoveryRequired(_)
        ));

        let rec = mk_record(tmp.path(), ActivationStage::ModPublished);
        write_record_atomic(&state_dir, &rec).unwrap();
        assert!(matches!(
            recover_pending_activation(&state_dir, &cfg_b),
            RecoveryOutcome::RecoveryRequired(_)
        ));
    }

    #[test]
    fn config_lock_prevents_concurrent_activation_writers() {
        let tmp = TempDir::new();
        let state_dir = tmp.path().join("state");
        let cfg = tmp.path().join("cfg");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cfg).unwrap();

        let lock1 = ConfigLock::try_acquire(&state_dir, &cfg).unwrap();
        assert!(ConfigLock::try_acquire(&state_dir, &cfg).is_err());
        drop(lock1);
        assert!(ConfigLock::try_acquire(&state_dir, &cfg).is_ok());
    }

    #[test]
    fn publish_primitives_never_overwrite_existing_targets() {
        let tmp = TempDir::new();
        let src_file = tmp.path().join("src.json");
        let dst_file = tmp.path().join("dst.json");
        fs::write(&src_file, "new").unwrap();
        fs::write(&dst_file, "existing").unwrap();
        assert!(publish_file_no_overwrite(&src_file, &dst_file).is_err());
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "existing");

        let src_dir = tmp.path().join("src-dir");
        let dst_dir = tmp.path().join("dst-dir");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        fs::write(dst_dir.join("keep.txt"), "keep").unwrap();
        assert!(publish_dir_no_overwrite(&src_dir, &dst_dir).is_err());
        assert_eq!(
            fs::read_to_string(dst_dir.join("keep.txt")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn stage_aware_cleanup_skips_unpublished_artifacts_and_preserves_existing_files() {
        let tmp = TempDir::new();
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();

        // 1. Prepared 阶段只删 staging_dir，绝不碰已存在的 mod_dir 与 layout_path（即使摘要一致）
        let prepared = mk_record(tmp.path(), ActivationStage::Prepared);
        fs::create_dir_all(&prepared.staging_dir).unwrap();
        fs::create_dir_all(&prepared.mod_dir).unwrap();
        fs::write(
            prepared.mod_dir.join("mod.json"),
            br#"{"id":"mod.local.session-stats"}"#,
        )
        .unwrap();
        fs::write(prepared.mod_dir.join("index.tsx"), b"export default 1;").unwrap();
        fs::write(
            &prepared.layout_path,
            include_bytes!("../../../defaults/layouts/main.json"),
        )
        .unwrap();

        safe_cleanup_artifacts(&prepared).unwrap();
        assert!(!prepared.staging_dir.exists());
        assert!(prepared.mod_dir.join("mod.json").exists());
        assert!(prepared.layout_path.exists());

        // 2. ModPublished 阶段遇到已存在且内容不同的冲突 layout_path：
        //    不得校验/删除 layout_path，必须正常清掉本次已发布的 mod_dir 与 staging_dir。
        let mut mod_pub = mk_record(tmp.path(), ActivationStage::ModPublished);
        fs::create_dir_all(&mod_pub.staging_dir).unwrap();
        let conflicting_layout = serde_json::to_vec_pretty(&json!({
            "version": 1,
            "name": "main-session-stats",
            "root": { "type": "block", "id": "other", "content": { "mod": "conversation" } }
        }))
        .unwrap();
        fs::write(&mod_pub.layout_path, &conflicting_layout).unwrap();

        safe_cleanup_artifacts(&mod_pub).unwrap();
        assert!(!mod_pub.staging_dir.exists());
        assert!(!mod_pub.mod_dir.exists());
        assert_eq!(fs::read(&mod_pub.layout_path).unwrap(), conflicting_layout);

        // 3. 启动恢复在 ModPublished 阶段同样跳过冲突 layout_path 并清理 mod_dir + activation.json
        fs::create_dir_all(&mod_pub.staging_dir).unwrap();
        fs::create_dir_all(&mod_pub.mod_dir).unwrap();
        fs::write(
            mod_pub.mod_dir.join("mod.json"),
            br#"{"id":"mod.local.session-stats"}"#,
        )
        .unwrap();
        fs::write(mod_pub.mod_dir.join("index.tsx"), b"export default 1;").unwrap();
        write_record_atomic(&state_dir, &mod_pub).unwrap();
        assert_eq!(
            recover_pending_activation(&state_dir, &mod_pub.config_root),
            RecoveryOutcome::Cleaned
        );
        assert!(!mod_pub.mod_dir.exists());
        assert!(!mod_pub.staging_dir.exists());
        assert!(!record_path(&state_dir).unwrap().exists());
        assert_eq!(fs::read(&mod_pub.layout_path).unwrap(), conflicting_layout);

        // 4. RecoveryRequired 阶段拒绝自动清理
        mod_pub.stage = ActivationStage::RecoveryRequired;
        assert!(safe_cleanup_artifacts(&mod_pub).is_err());
        assert!(mod_pub.layout_path.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_activation_accepts_panel_toolbox_grant_and_rolls_back_mod_on_layout_conflict()
    {
        use crate::{
            headless::cdp,
            preview,
            runtime_hooks::{BoxFuture, DevContext, ModBuildHook, WebRuntimeHook},
            service::{Grant, Service},
            telemetry, verify,
        };
        use ewe_core::{agent::AgentManager, host::HostRegistry, snapshot::LiveSnapshotStore};
        use ewe_shell::{
            devtools::{Observations, Slot, State},
            engine::ShellEngine,
        };
        use std::sync::atomic::{AtomicBool, Ordering};

        struct ReadyWebRuntime;

        impl WebRuntimeHook for ReadyWebRuntime {
            fn runtime_search_dirs(
                &self,
                cache_dir: &Path,
                public_dir: Option<&Path>,
            ) -> Vec<PathBuf> {
                let mut dirs = Vec::new();
                if let Some(d) = public_dir {
                    dirs.push(d.join("nsh"));
                }
                dirs.push(cache_dir.join("nsh-web"));
                dirs
            }

            fn browser_js_files(&self) -> &'static [&'static str] {
                &["host.js"]
            }

            fn is_ready(&self, _cache_dir: &Path, _public_dir: Option<&Path>) -> bool {
                true
            }
        }

        struct Hook {
            obs: Arc<Mutex<Observations>>,
            conflict_layout_path: Option<(PathBuf, Vec<u8>)>,
            invalidated: Arc<AtomicBool>,
        }

        impl ModBuildHook for Hook {
            fn compile_and_verify<'a>(
                &'a self,
                mod_key: &'a str,
                _expected_caps: &'a Value,
            ) -> BoxFuture<'a, Result<Option<String>>> {
                let conflict = self.conflict_layout_path.clone();
                let obs = Arc::clone(&self.obs);
                let key = mod_key.to_owned();
                Box::pin(async move {
                    if let Some((path, bytes)) = conflict {
                        fs::write(path, bytes)?;
                    }
                    let mut guard = obs.lock().unwrap();
                    let rev = guard.source(&key, "fp-act-1");
                    let _ = guard.built(&key, &rev, "0.1.0");
                    Ok(Some(rev))
                })
            }

            fn invalidate(&self, _mod_key: &str) {
                self.invalidated.store(true, Ordering::SeqCst);
            }
        }

        let tmp = TempDir::new();
        let config_dir = tmp.path().join("config");
        let data_dir = tmp.path().join("data");
        let state_dir = tmp.path().join("state");
        let cache_dir = tmp.path().join("cache");
        let frame_dir = config_dir.join("frame");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::create_dir_all(config_dir.join("extensions")).unwrap();
        fs::create_dir_all(&frame_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_dir.join("nsh-web/browser")).unwrap();
        fs::write(cache_dir.join("nsh-web/nsh.wasm"), b"\0asm\x01\0\0\0").unwrap();
        fs::write(cache_dir.join("nsh-web/nsh.js"), "").unwrap();
        fs::write(cache_dir.join("nsh-web/browser/host.js"), "").unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../defaults/layouts/main.json"),
        )
        .unwrap();
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        ewe_shell::mods::sync::sync_shipped_extensions(
            &defaults_dir.join("extensions"),
            &config_dir.join("extensions"),
        )
        .unwrap();
        ewe_shell::mods::sync::rebuild_frame_dir(&defaults_dir.join("frame"), &frame_dir).unwrap();
        ewe_shell::mods::sdk::sync_sdk_declarations(&config_dir).unwrap();

        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots).unwrap(),
        ));
        let agents = Arc::new(Mutex::new(AgentManager::new()));
        let registry = Arc::new(HostRegistry::new());
        let (state_tx, _) = tokio::sync::broadcast::channel(16);
        let obs = Arc::new(Mutex::new(Observations::new(
            Ulid::new().to_string(),
            registry.method_names(),
        )));
        obs.lock().unwrap().connect_with_platform("web-1", "web");

        let invalidated = Arc::new(AtomicBool::new(false));
        let svc = Arc::new(Service {
            id: obs.lock().unwrap().instance_id().to_owned(),
            host_platform: "web",
            ctx: DevContext {
                shell: Arc::clone(&shell),
                agents,
                registry,
                dev_defaults: false,
                config_dir: config_dir.clone(),
                data_dir,
                state_dir: state_dir.clone(),
                cache_dir,
                user_mods_dir: config_dir.join("extensions"),
                user_frame_dir: frame_dir,
                state_tx: state_tx.clone(),
            },
            public: Mutex::new(None),
            obs: Arc::clone(&obs),
            previews: Arc::new(preview::PreviewHub::default()),
            cdp: Arc::new(cdp::CdpManager::new(None, cdp::CdpTimeouts::default())),
            verifies: verify::VerifyStore::default(),
            activations: ActivationHub::default(),
            web_mods: Mutex::new(Some(Arc::new(Hook {
                obs: Arc::clone(&obs),
                conflict_layout_path: None,
                invalidated: Arc::clone(&invalidated),
            }))),
            web_runtime: Mutex::new(Some(Arc::new(ReadyWebRuntime))),
            web_addr: Mutex::new(None),
            preview_worker: Mutex::new(None),
            desktop_mods: Mutex::new(None),
            control: Mutex::default(),
            telemetry: Arc::new(telemetry::TelemetryStore::ephemeral()),
        });

        let workspace = Arc::new(Mutex::new(drafts::Workspace::default()));
        svc.control.lock().unwrap().grants.insert(
            "web-1".into(),
            Grant {
                token: "tok-act".into(),
                block: "panel-toolbox".into(),
                preview: true,
                capture: true,
                workspace: Some(workspace),
                expires: Instant::now() + Duration::from_secs(600),
            },
        );

        let created = svc
            .draft(
                "web-1",
                Some("tok-act"),
                "dev.draft.create",
                &json!({
                    "viewId": "web-1",
                    "modKey": "session-stats",
                    "blockId": "workspace-side",
                    "operationId": "op-act-create"
                }),
            )
            .unwrap();
        let draft_id = created["draftId"].as_str().unwrap().to_owned();
        let svc_check = Arc::clone(&svc);
        let draft_id_check = draft_id.clone();
        let checked = tokio::task::spawn_blocking(move || {
            svc_check
                .draft(
                    "web-1",
                    Some("tok-act"),
                    "dev.build.check",
                    &json!({
                        "viewId": "web-1",
                        "draftId": draft_id_check,
                        "operationId": "op-act-check"
                    }),
                )
                .unwrap()
        })
        .await
        .unwrap();
        let rev = checked["revision"].as_str().unwrap().to_owned();

        // A. panel-toolbox 授权下确认启用成功（不再误报 denied），且可正常回滚
        let req1 = svc
            .activation(
                "web-1",
                Some("tok-act"),
                "dev.activation.request",
                &json!({
                    "viewId": "web-1",
                    "draftId": draft_id,
                    "revision": rev,
                    "operationId": "op-act-req-1"
                }),
            )
            .unwrap();
        let code1 = req1["code"].as_str().unwrap().to_owned();

        let mut rx = state_tx.subscribe();
        let obs_mount = Arc::clone(&obs);
        let mount_task = tokio::spawn(async move {
            let _ = rx.recv().await;
            let mut guard = obs_mount.lock().unwrap();
            let built_rev = guard.inspect("web-1", "panel-session-stats", "session-stats")
                ["builtRevision"]
                .as_str()
                .map(str::to_owned);
            guard.receive(
                "web-1",
                Slot::new(
                    "web-1".into(),
                    "panel-session-stats".into(),
                    "session-stats".into(),
                    1,
                    built_rev.clone(),
                    State::Loading,
                    true,
                    320.0,
                    600.0,
                ),
            );
            guard.receive(
                "web-1",
                Slot::new(
                    "web-1".into(),
                    "panel-session-stats".into(),
                    "session-stats".into(),
                    1,
                    built_rev,
                    State::Mounted,
                    true,
                    320.0,
                    600.0,
                ),
            );
        });

        let activated = svc.confirm_activation_from_host_tty(&code1).await.unwrap();
        mount_task.await.unwrap();
        assert_eq!(activated["status"], "activated");
        assert_eq!(shell.lock().unwrap().active_layout_name, "main-session-stats");
        assert!(config_dir.join("extensions/session-stats/extension.json").is_file());
        assert!(config_dir.join("layouts/main-session-stats.json").is_file());

        let rolled = svc.rollback_last_from_host_tty().unwrap();
        assert_eq!(rolled["status"], "rolled_back");
        assert_eq!(rolled["switchedBack"], true);
        assert_eq!(shell.lock().unwrap().active_layout_name, "main");
        assert!(!config_dir.join("extensions/session-stats").exists());
        assert!(!config_dir.join("layouts/main-session-stats.json").exists());

        // B. ModPublished 后并发出现冲突 layout.json：
        //    必须返回 base_changed、完整清理半成品 mod_dir 与 activation.json，并保留冲突布局文件。
        let conflict_path = config_dir.join("layouts/main-session-stats.json");
        let conflict_bytes = serde_json::to_vec_pretty(&json!({
            "version": 1,
            "name": "main-session-stats",
            "root": { "type": "block", "id": "other", "content": { "mod": "conversation" } }
        }))
        .unwrap();
        invalidated.store(false, Ordering::SeqCst);
        *svc.web_mods.lock().unwrap() = Some(Arc::new(Hook {
            obs: Arc::clone(&obs),
            conflict_layout_path: Some((conflict_path.clone(), conflict_bytes.clone())),
            invalidated: Arc::clone(&invalidated),
        }));

        let req2 = svc
            .activation(
                "web-1",
                Some("tok-act"),
                "dev.activation.request",
                &json!({
                    "viewId": "web-1",
                    "draftId": draft_id,
                    "revision": rev,
                    "operationId": "op-act-req-2"
                }),
            )
            .unwrap();
        let code2 = req2["code"].as_str().unwrap().to_owned();

        let conflict_res = svc.confirm_activation_from_host_tty(&code2).await;
        assert_eq!(conflict_res, Err("base_changed"));
        assert!(invalidated.load(Ordering::SeqCst));
        assert!(!config_dir.join("extensions/session-stats").exists());
        assert!(!record_path(&state_dir).unwrap().exists());
        assert_eq!(fs::read(&conflict_path).unwrap(), conflict_bytes);
        assert_eq!(shell.lock().unwrap().active_layout_name, "main");
    }
}
