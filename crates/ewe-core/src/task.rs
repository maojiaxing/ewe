//! P3：持久化任务检查点模型与中断后只读事实核对（独立于 `conversations.json`）。
//!
//! 职责边界：
//! - 原子持久化到 `<state_dir>/tasks/<task_id>.json`
//! - 区分 `Running / WaitingApproval / WaitingUpgrade / UnknownOutcome / Completed / Failed`
//! - 发生 Worker 崩溃、机器重启或 Sheepcote 升级中断后，先对真实工作区文件、Git 状态与运行版本做只读核对，
//!   无法证实副作用结果时停留在 `UnknownOutcome` 请求人工确认，绝不自动重试有副作用操作或批准旧审批。

use crate::{
    host::{HostModule, HostRegistry, host_methods},
    snapshot::{LiveSnapshotStore, topics},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Running,
    WaitingApproval,
    WaitingUpgrade,
    UnknownOutcome,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedStep {
    pub name: String,
    pub evidence_digest: String,
    pub verified_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingSideEffect {
    pub kind: String,
    pub target: String,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCheckpoint {
    pub task_id: String,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_id: Option<String>,
    pub state: TaskState,
    pub goal: String,
    pub workspace_root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_worker_version: Option<String>,
    #[serde(default)]
    pub verified_steps: Vec<VerifiedStep>,
    #[serde(default)]
    pub pending_side_effects: Vec<PendingSideEffect>,
    #[serde(default)]
    pub remaining_acceptance: Vec<String>,
    pub updated_at: u64,
}

/// 宿主只读核对后得出的客观现实快照与恢复建议。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryAudit {
    pub task_id: String,
    pub workspace_exists: bool,
    pub git_head: Option<String>,
    pub git_dirty: Option<bool>,
    pub observed_worker_version: Option<String>,
    pub unresolved_side_effects: Vec<PendingSideEffect>,
    pub requires_human_confirmation: bool,
    pub suggested_state: TaskState,
    pub summary: String,
}

impl RecoveryAudit {
    /// 生成供新 Turn 显式接续的只读事实摘要（明确指出原 Turn 已中断，不伪装原回合恢复）。
    pub fn format_resume_prompt(&self, cp: &TaskCheckpoint) -> String {
        format!(
            "[Task Recovery Checkpoint]\n\
             The previous turn was interrupted; this is a new turn resuming task `{}`.\n\
             - Goal: {}\n\
             - Observed workspace exists: {}, git HEAD: {}, dirty: {:?}\n\
             - Observed worker version: {}\n\
             - Verified steps: {}\n\
             - Remaining acceptance: {}\n\
             - Audit summary: {}",
            cp.task_id,
            cp.goal,
            self.workspace_exists,
            self.git_head.as_deref().unwrap_or("unknown"),
            self.git_dirty,
            self.observed_worker_version.as_deref().unwrap_or("unknown"),
            cp.verified_steps
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            cp.remaining_acceptance.join("; "),
            self.summary,
        )
    }
}

#[derive(Debug, Clone)]
pub struct TaskCheckpointStore {
    dir: PathBuf,
}

impl TaskCheckpointStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join("tasks"),
        }
    }

    fn path_for(&self, task_id: &str) -> Result<PathBuf> {
        ensure!(
            !task_id.is_empty()
                && task_id.len() <= 96
                && task_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
            "非法的 task_id: {task_id}"
        );
        Ok(self.dir.join(format!("{task_id}.json")))
    }

    pub fn save(&self, checkpoint: &mut TaskCheckpoint) -> Result<PathBuf> {
        let path = self.path_for(&checkpoint.task_id)?;
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("创建检查点目录失败: {}", self.dir.display()))?;
        checkpoint.updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let bytes = serde_json::to_vec_pretty(checkpoint)?;
        crate::copy_store::write_atomic(&path, &bytes)
            .with_context(|| format!("原子写入检查点失败: {}", path.display()))?;
        Ok(path)
    }

    pub fn load(&self, task_id: &str) -> Result<Option<TaskCheckpoint>> {
        let path = self.path_for(task_id)?;
        if !path.is_file() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        Ok(Some(serde_json::from_str(&raw)?))
    }

    pub fn delete(&self, task_id: &str) -> Result<bool> {
        let path = self.path_for(task_id)?;
        if !path.is_file() {
            return Ok(false);
        }
        fs::remove_file(&path)?;
        Ok(true)
    }

    pub fn list_incomplete(&self) -> Vec<TaskCheckpoint> {
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut items = Vec::new();
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&p)
                && let Ok(cp) = serde_json::from_str::<TaskCheckpoint>(&raw)
                && !matches!(cp.state, TaskState::Completed | TaskState::Failed)
            {
                items.push(cp);
            }
        }
        items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        items
    }
}

/// 在中断后只读核查真实工作区、Git 提交、产物与当前 Worker 版本，再决定是否可继续或须人工确认。
pub fn audit_checkpoint_after_interruption(
    cp: &TaskCheckpoint,
    observed_worker_version: Option<&str>,
) -> RecoveryAudit {
    let target_dir = cp.worktree_path.as_deref().unwrap_or(&cp.workspace_root);
    let workspace_exists = target_dir.is_dir();

    let (git_head, git_dirty) = if workspace_exists {
        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(target_dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        let dirty = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(target_dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty());
        (head, dirty)
    } else {
        (None, None)
    };

    let mut unresolved = Vec::new();
    for se in &cp.pending_side_effects {
        let verified = match se.kind.as_str() {
            "upgrade" => se
                .expected_value
                .as_deref()
                .is_some_and(|want| observed_worker_version == Some(want)),
            "artifact" => {
                verify_file_target(target_dir, &se.target, se.expected_value.as_deref(), true)
            }
            "file_write" => {
                verify_file_target(target_dir, &se.target, se.expected_value.as_deref(), false)
            }
            "git_commit" => se.expected_value.as_deref().is_some_and(|commit| {
                workspace_exists
                    && Command::new("git")
                        .args(["merge-base", "--is-ancestor", commit, "HEAD"])
                        .current_dir(target_dir)
                        .status()
                        .ok()
                        .is_some_and(|s| s.success())
            }),
            _ => false,
        };
        if !verified {
            unresolved.push(se.clone());
        }
    }

    let (suggested_state, requires_human_confirmation, summary) = if !workspace_exists {
        (
            TaskState::UnknownOutcome,
            true,
            format!("工作目录不存在（{}），需人工确认", target_dir.display()),
        )
    } else if cp.state == TaskState::WaitingUpgrade {
        match (&cp.target_worker_version, observed_worker_version) {
            (Some(want), Some(actual)) if want == actual && unresolved.is_empty() => (
                TaskState::Running,
                false,
                format!("Sheepcote Worker 已核对升级至 {actual}，可开启新 Turn 继续验收"),
            ),
            (Some(want), Some(actual)) if want == actual => (
                TaskState::UnknownOutcome,
                true,
                format!(
                    "Sheepcote Worker 已升级至 {actual}，但仍有 {} 项未证实副作用，请人工核对后再继续",
                    unresolved.len()
                ),
            ),
            (Some(want), actual) => (
                TaskState::WaitingUpgrade,
                true,
                format!(
                    "等待 Sheepcote 升级至 {want}（当前实测版本：{:?}），请先完成升级或回滚",
                    actual
                ),
            ),
            (None, _) => (
                TaskState::UnknownOutcome,
                true,
                "缺少目标升级版本记录，需人工核对".to_string(),
            ),
        }
    } else if !unresolved.is_empty()
        || matches!(
            cp.state,
            TaskState::WaitingApproval | TaskState::UnknownOutcome
        )
    {
        (
            TaskState::UnknownOutcome,
            true,
            if !unresolved.is_empty() {
                format!(
                    "存在 {} 项未证实副作用或待审批操作，已暂停自动续跑，请人工核对实际文件后再继续",
                    unresolved.len()
                )
            } else {
                "上次中断后任务结果待确认，已暂停自动续跑，请人工核对实际文件后再继续".to_string()
            },
        )
    } else {
        (
            TaskState::Running,
            false,
            "已核对工作区状态，无未决副作用，可从已验证步骤开启新 Turn 继续".to_string(),
        )
    };

    RecoveryAudit {
        task_id: cp.task_id.clone(),
        workspace_exists,
        git_head,
        git_dirty,
        observed_worker_version: observed_worker_version.map(str::to_string),
        unresolved_side_effects: unresolved,
        requires_human_confirmation,
        suggested_state,
        summary,
    }
}

/// 对 `artifact` / `file_write` 做只读存在性与 BLAKE3 哈希核对；
/// `file_write` 必须给出 `blake3:<hex>` 期望摘要才可自动证实，防止把未写完的脏文件误判为已成功。
fn verify_file_target(
    base_dir: &Path,
    raw_target: &str,
    expected_digest: Option<&str>,
    allow_existence_only: bool,
) -> bool {
    let target = Path::new(raw_target);
    let resolved = if target.is_absolute() {
        target.to_path_buf()
    } else {
        base_dir.join(target)
    };
    if !resolved.is_file() {
        return false;
    }
    let Some(expected) = expected_digest.map(str::trim).filter(|s| !s.is_empty()) else {
        return allow_existence_only;
    };
    let Some(want_hex) = expected.strip_prefix("blake3:") else {
        return false;
    };
    let Ok(bytes) = fs::read(&resolved) else {
        return false;
    };
    blake3::hash(&bytes).to_hex().as_str() == want_hex
}

/// 在锁外完成检查点磁盘扫描与只读 git 审计，生成 `topics::TASKS` 快照值。
pub fn build_tasks_snapshot(
    store: &TaskCheckpointStore,
    observed_worker_version: Option<&str>,
) -> Value {
    let items: Vec<Value> = store
        .list_incomplete()
        .into_iter()
        .map(|cp| {
            let audit = audit_checkpoint_after_interruption(&cp, observed_worker_version);
            json!({
                "checkpoint": cp,
                "audit": audit,
            })
        })
        .collect();
    json!({ "items": items })
}

/// 将未完成检查点与只读审计摘要同步写入 `LiveSnapshotStore`（`topics::TASKS`）。
/// 注意：同步调用方应优先先调用 `build_tasks_snapshot` 再锁 `snapshots` 发布，避免持锁期间执行磁盘与 git I/O。
pub fn sync_tasks_snapshot(
    store: &TaskCheckpointStore,
    observed_worker_version: Option<&str>,
    snapshots: &mut LiveSnapshotStore,
) -> Value {
    let val = build_tasks_snapshot(store, observed_worker_version);
    snapshots.publish(topics::TASKS, val.clone());
    val
}

/// 在 `spawn_blocking` 中完成磁盘遍历与 git 只读审计，再短暂获取 `snapshots` 锁发布快照。
pub async fn refresh_tasks_snapshot(
    store: Arc<TaskCheckpointStore>,
    observed_worker_version: Option<String>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
) -> Result<Value> {
    let val = tokio::task::spawn_blocking(move || {
        build_tasks_snapshot(&store, observed_worker_version.as_deref())
    })
    .await
    .context("刷新任务检查点快照任务异常中断")?;
    snapshots.lock().unwrap().publish(topics::TASKS, val.clone());
    Ok(val)
}

/// 向统一 `HostRegistry` 暴露 P3 任务检查点 CRUD 与只读审计接口（不含自动重放副作用的恢复命令）。
pub struct TaskModule {
    store: Arc<TaskCheckpointStore>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    worker_version: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
}

impl TaskModule {
    pub fn new(
        store: Arc<TaskCheckpointStore>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        worker_version: Arc<dyn Fn() -> Option<String> + Send + Sync>,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            store,
            snapshots,
            worker_version,
            on_changed,
        }
    }
}

impl HostModule for TaskModule {
    fn name(&self) -> &'static str {
        "tasks"
    }

    fn register(&self, reg: &mut HostRegistry) {
        {
            let store = Arc::clone(&self.store);
            let snapshots = Arc::clone(&self.snapshots);
            let worker_version = Arc::clone(&self.worker_version);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::TASK_CHECKPOINT_UPSERT,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let snapshots = Arc::clone(&snapshots);
                    let worker_version = Arc::clone(&worker_version);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let mut cp: TaskCheckpoint =
                            serde_json::from_value(payload).context("解析 TaskCheckpoint 失败")?;
                        let ver = worker_version();
                        let store_for_io = Arc::clone(&store);
                        let (saved_cp, snap_val) = tokio::task::spawn_blocking(move || {
                            store_for_io.save(&mut cp)?;
                            let val = build_tasks_snapshot(&store_for_io, ver.as_deref());
                            Ok::<_, anyhow::Error>((cp, val))
                        })
                        .await
                        .context("保存任务检查点任务异常中断")??;
                        snapshots.lock().unwrap().publish(topics::TASKS, snap_val);
                        on_changed();
                        Ok(json!({ "ok": true, "checkpoint": saved_cp }))
                    })
                }),
            );
        }
        {
            let store = Arc::clone(&self.store);
            let snapshots = Arc::clone(&self.snapshots);
            let worker_version = Arc::clone(&self.worker_version);
            reg.register_method(
                host_methods::TASK_CHECKPOINT_LIST,
                Arc::new(move |_| {
                    let store = Arc::clone(&store);
                    let snapshots = Arc::clone(&snapshots);
                    let worker_version = Arc::clone(&worker_version);
                    Box::pin(async move {
                        let ver = worker_version();
                        refresh_tasks_snapshot(store, ver, snapshots).await
                    })
                }),
            );
        }
        {
            let store = Arc::clone(&self.store);
            let worker_version = Arc::clone(&self.worker_version);
            reg.register_method(
                host_methods::TASK_CHECKPOINT_AUDIT,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let worker_version = Arc::clone(&worker_version);
                    Box::pin(async move {
                        let task_id = payload["taskId"]
                            .as_str()
                            .or_else(|| payload["task_id"].as_str())
                            .context("缺少 taskId")?
                            .to_string();
                        let ver = worker_version();
                        let (cp, audit, resume_prompt) = tokio::task::spawn_blocking(move || {
                            let cp = store
                                .load(&task_id)?
                                .ok_or_else(|| anyhow::anyhow!("未找到任务检查点 {task_id}"))?;
                            let audit = audit_checkpoint_after_interruption(&cp, ver.as_deref());
                            let resume_prompt = audit.format_resume_prompt(&cp);
                            Ok::<_, anyhow::Error>((cp, audit, resume_prompt))
                        })
                        .await
                        .context("审计任务检查点任务异常中断")??;
                        Ok(json!({
                            "checkpoint": cp,
                            "audit": audit,
                            "resumePrompt": resume_prompt,
                        }))
                    })
                }),
            );
        }
        {
            let store = Arc::clone(&self.store);
            let snapshots = Arc::clone(&self.snapshots);
            let worker_version = Arc::clone(&self.worker_version);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::TASK_CHECKPOINT_DISMISS,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let snapshots = Arc::clone(&snapshots);
                    let worker_version = Arc::clone(&worker_version);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let task_id = payload["taskId"]
                            .as_str()
                            .or_else(|| payload["task_id"].as_str())
                            .context("缺少 taskId")?
                            .to_string();
                        let ver = worker_version();
                        let (removed, snap_val) = tokio::task::spawn_blocking(move || {
                            let removed = store.delete(&task_id)?;
                            let val = build_tasks_snapshot(&store, ver.as_deref());
                            Ok::<_, anyhow::Error>((removed, val))
                        })
                        .await
                        .context("移除任务检查点任务异常中断")??;
                        snapshots.lock().unwrap().publish(topics::TASKS, snap_val);
                        on_changed();
                        Ok(json!({ "ok": removed }))
                    })
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_store_persists_and_audits_upgrade_and_unknown_side_effects() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-task-cp-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let store = TaskCheckpointStore::new(&dir.join("state"));

        // 1) 未证实的文件写操作必须暂停人工确认
        let mut cp1 = TaskCheckpoint {
            task_id: "task-write-interrupt".into(),
            conversation_id: "session-1".into(),
            last_turn_id: Some("turn-1".into()),
            state: TaskState::Running,
            goal: "更新配置".into(),
            workspace_root: ws.clone(),
            worktree_path: None,
            base_commit: None,
            target_commit: None,
            target_worker_version: None,
            verified_steps: vec![VerifiedStep {
                name: "build".into(),
                evidence_digest: "abc".into(),
                verified_at: 1,
            }],
            pending_side_effects: vec![PendingSideEffect {
                kind: "file_write".into(),
                target: "src/main.rs".into(),
                idempotency_key: "op-1".into(),
                expected_value: None,
            }],
            remaining_acceptance: vec!["cargo test".into()],
            updated_at: 0,
        };
        store.save(&mut cp1).unwrap();
        let loaded = store.load("task-write-interrupt").unwrap().unwrap();
        let audit1 = audit_checkpoint_after_interruption(&loaded, Some("0.2.3"));
        assert_eq!(audit1.suggested_state, TaskState::UnknownOutcome);
        assert!(audit1.requires_human_confirmation);
        assert_eq!(audit1.unresolved_side_effects.len(), 1);

        // 2) Sheepcote 升级前保存 WaitingUpgrade，升级后核对实际版本放行续接
        let mut cp2 = TaskCheckpoint {
            task_id: "task-upgrade".into(),
            conversation_id: "session-2".into(),
            last_turn_id: Some("turn-9".into()),
            state: TaskState::WaitingUpgrade,
            goal: "升级 Sheepcote 后复测".into(),
            workspace_root: ws.clone(),
            worktree_path: None,
            base_commit: None,
            target_commit: None,
            target_worker_version: Some("0.3.0".into()),
            verified_steps: vec![],
            pending_side_effects: vec![PendingSideEffect {
                kind: "upgrade".into(),
                target: "sheepcote".into(),
                idempotency_key: "upg-0.3.0".into(),
                expected_value: Some("0.3.0".into()),
            }],
            remaining_acceptance: vec!["verify reconnect".into()],
            updated_at: 0,
        };
        store.save(&mut cp2).unwrap();

        let audit_before = audit_checkpoint_after_interruption(&cp2, Some("0.2.3"));
        assert_eq!(audit_before.suggested_state, TaskState::WaitingUpgrade);
        assert!(audit_before.requires_human_confirmation);

        let audit_after = audit_checkpoint_after_interruption(&cp2, Some("0.3.0"));
        assert_eq!(audit_after.suggested_state, TaskState::Running);
        assert!(!audit_after.requires_human_confirmation);
        assert!(
            audit_after
                .format_resume_prompt(&cp2)
                .contains("new turn resuming task")
        );

        assert_eq!(store.list_incomplete().len(), 2);

        // 3) file_write 必须命中精确 blake3 哈希才算已证实
        let target_file = ws.join("out.txt");
        fs::write(&target_file, b"expected-content").unwrap();
        let good_hash = format!("blake3:{}", blake3::hash(b"expected-content").to_hex());
        let mut cp3 = TaskCheckpoint {
            task_id: "task-file-hash".into(),
            conversation_id: "session-3".into(),
            last_turn_id: None,
            state: TaskState::Running,
            goal: "写入结果文件".into(),
            workspace_root: ws.clone(),
            worktree_path: None,
            base_commit: None,
            target_commit: None,
            target_worker_version: None,
            verified_steps: vec![],
            pending_side_effects: vec![PendingSideEffect {
                kind: "file_write".into(),
                target: "out.txt".into(),
                idempotency_key: "op-hash".into(),
                expected_value: Some(good_hash),
            }],
            remaining_acceptance: vec![],
            updated_at: 0,
        };
        store.save(&mut cp3).unwrap();
        let audit_ok = audit_checkpoint_after_interruption(&cp3, None);
        assert_eq!(audit_ok.suggested_state, TaskState::Running);
        assert!(!audit_ok.requires_human_confirmation);

        fs::write(&target_file, b"corrupted").unwrap();
        let audit_bad = audit_checkpoint_after_interruption(&cp3, None);
        assert_eq!(audit_bad.suggested_state, TaskState::UnknownOutcome);
        assert!(audit_bad.requires_human_confirmation);

        // 4) 显式 UnknownOutcome 即使没有结构化 pending_side_effects 也必须保留人工确认门控
        let cp4 = TaskCheckpoint {
            task_id: "task-explicit-unknown".into(),
            conversation_id: "session-4".into(),
            last_turn_id: Some("turn-4".into()),
            state: TaskState::UnknownOutcome,
            goal: "核对中断前改动".into(),
            workspace_root: ws.clone(),
            worktree_path: None,
            base_commit: None,
            target_commit: None,
            target_worker_version: None,
            verified_steps: vec![],
            pending_side_effects: vec![],
            remaining_acceptance: vec![],
            updated_at: 0,
        };
        let audit_explicit_unknown = audit_checkpoint_after_interruption(&cp4, Some("0.3.0"));
        assert_eq!(
            audit_explicit_unknown.suggested_state,
            TaskState::UnknownOutcome
        );
        assert!(audit_explicit_unknown.requires_human_confirmation);

        // 5) WaitingUpgrade 版本已升级但仍有未证实副作用时应转入 UnknownOutcome
        let cp5 = TaskCheckpoint {
            task_id: "task-upgrade-with-unresolved".into(),
            conversation_id: "session-5".into(),
            last_turn_id: None,
            state: TaskState::WaitingUpgrade,
            goal: "升级并核对产物".into(),
            workspace_root: ws.clone(),
            worktree_path: None,
            base_commit: None,
            target_commit: None,
            target_worker_version: Some("0.3.0".into()),
            verified_steps: vec![],
            pending_side_effects: vec![PendingSideEffect {
                kind: "file_write".into(),
                target: "missing.txt".into(),
                idempotency_key: "op-missing".into(),
                expected_value: Some("blake3:00".into()),
            }],
            remaining_acceptance: vec![],
            updated_at: 0,
        };
        let audit_upg_unresolved = audit_checkpoint_after_interruption(&cp5, Some("0.3.0"));
        assert_eq!(
            audit_upg_unresolved.suggested_state,
            TaskState::UnknownOutcome
        );
        assert!(audit_upg_unresolved.requires_human_confirmation);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_task_checkpoint_saves_do_not_collide() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-task-race-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = std::sync::Arc::new(TaskCheckpointStore::new(&dir));
        let mut handles = Vec::new();
        for t in 0..8usize {
            let s = std::sync::Arc::clone(&store);
            let ws = dir.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..10usize {
                    let mut cp = TaskCheckpoint {
                        task_id: "shared-task".into(),
                        conversation_id: format!("session-{t}"),
                        last_turn_id: Some(format!("turn-{i}")),
                        state: TaskState::Running,
                        goal: format!("goal-{t}-{i}"),
                        workspace_root: ws.clone(),
                        worktree_path: None,
                        base_commit: None,
                        target_commit: None,
                        target_worker_version: None,
                        verified_steps: vec![],
                        pending_side_effects: vec![],
                        remaining_acceptance: vec![],
                        updated_at: 0,
                    };
                    s.save(&mut cp).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let loaded = store.load("shared-task").unwrap().expect("checkpoint exists");
        assert_eq!(loaded.task_id, "shared-task");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refresh_tasks_snapshot_publishes_via_spawn_blocking() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-task-refresh-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = Arc::new(TaskCheckpointStore::new(&dir));
        let mut cp = TaskCheckpoint {
            task_id: "task-bg".into(),
            conversation_id: "session-1".into(),
            last_turn_id: None,
            state: TaskState::Running,
            goal: "verify off-lock refresh".into(),
            workspace_root: dir.clone(),
            worktree_path: None,
            base_commit: None,
            target_commit: None,
            target_worker_version: None,
            verified_steps: vec![],
            pending_side_effects: vec![],
            remaining_acceptance: vec![],
            updated_at: 0,
        };
        store.save(&mut cp).unwrap();

        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let val = refresh_tasks_snapshot(store, Some("0.2.0".into()), Arc::clone(&snapshots))
            .await
            .unwrap();
        assert_eq!(val["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            snapshots.lock().unwrap().get(topics::TASKS).unwrap()["items"][0]["checkpoint"]
                ["taskId"],
            "task-bg"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
