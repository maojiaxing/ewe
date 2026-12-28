//! Code 模式 Git Diff、单文件撤回、外置目录 Worktree 生命周期与 `AGENTS.md` 读写模块。
//!
//! 安全与架构不变量：
//! - 隔离 Worktree 统一建在 `$XDG_DATA_HOME/ewe/worktrees/<repo-blake3-8>/<slug>`，绝不污染主仓库 `git status`；
//! - `.worktreeinclude` 严格仅允许相对路径普通文件，拒绝 `..`、绝对路径与符号链接；
//! - `v1.git.revert_file` 严格校验相对路径在仓库内，防止路径穿越；
//! - `v1.git.worktree.remove` 存在未提交变更时默认拒绝静默删除；
//! - 远程主机优先探测 Bridge RPC，不支持时清晰降级返回 `remoteDegraded: true`。

use crate::{
    bridge::Bridge,
    copy_store::write_atomic,
    host::{HostModule, HostRegistry, host_methods},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const MAX_DIFF_BYTES: usize = 512 * 1024;
const MAX_AGENTS_MD_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitFileChange {
    pub path: String,
    pub status: String,
    pub added: u64,
    pub removed: u64,
    pub untracked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStatusResult {
    pub is_repo: bool,
    pub branch: Option<String>,
    pub is_worktree: bool,
    pub repo_root: Option<String>,
    pub files: Vec<GitFileChange>,
    pub total_added: u64,
    pub total_removed: u64,
    pub remote_degraded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .with_context(|| format!("执行 git {:?} 失败", args))
}

fn validate_relative_plain_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "路径不能为空");
    ensure!(!trimmed.contains('\0'), "路径包含非法字符");
    let p = Path::new(trimmed);
    ensure!(!p.is_absolute(), "仅允许相对路径: {trimmed}");
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("路径不允许穿越或根锚定: {trimmed}");
            }
        }
    }
    ensure!(!clean.as_os_str().is_empty(), "无效的相对路径: {trimmed}");
    Ok(clean)
}

fn ensure_no_symlink_components(root: &Path, rel: &Path) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            bail!("非法路径组件");
        };
        cur.push(seg);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            ensure!(
                !meta.file_type().is_symlink(),
                "拒绝符号链接路径: {}",
                cur.display()
            );
        }
    }
    Ok(cur)
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '-' || ch == '_' || ch == '/' || ch == ' ') && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 36 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        format!(
            "wt-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(1)
        )
    } else {
        trimmed
    }
}

pub fn git_status_local(cwd: &Path) -> Result<GitStatusResult> {
    if !cwd.is_dir() {
        return Ok(GitStatusResult {
            is_repo: false,
            branch: None,
            is_worktree: false,
            repo_root: None,
            files: Vec::new(),
            total_added: 0,
            total_removed: 0,
            remote_degraded: false,
            reason: Some("目录不存在".into()),
        });
    }
    let top_out = run_git(cwd, &["rev-parse", "--show-toplevel"])?;
    if !top_out.status.success() {
        return Ok(GitStatusResult {
            is_repo: false,
            branch: None,
            is_worktree: false,
            repo_root: None,
            files: Vec::new(),
            total_added: 0,
            total_removed: 0,
            remote_degraded: false,
            reason: Some("当前目录不是 Git 仓库".into()),
        });
    }
    let repo_root = String::from_utf8_lossy(&top_out.stdout).trim().to_string();
    let git_dir = run_git(cwd, &["rev-parse", "--git-dir"])
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let common_dir = run_git(cwd, &["rev-parse", "--git-common-dir"])
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let is_worktree = !git_dir.is_empty() && !common_dir.is_empty() && git_dir != common_dir;

    let branch = run_git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    let mut numstats: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for args in [
        &["diff", "--numstat"][..],
        &["diff", "--cached", "--numstat"][..],
    ] {
        if let Ok(out) = run_git(cwd, args)
            && out.status.success()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let parts: Vec<&str> = line.split('\t').collect();
                if parts.len() >= 3 {
                    let add = parts[0].parse::<u64>().unwrap_or(0);
                    let del = parts[1].parse::<u64>().unwrap_or(0);
                    let path = parts[2].trim().to_string();
                    let entry = numstats.entry(path).or_insert((0, 0));
                    entry.0 = entry.0.saturating_add(add);
                    entry.1 = entry.1.saturating_add(del);
                }
            }
        }
    }

    let status_out = run_git(cwd, &["status", "--porcelain=v1"])?;
    let mut files = Vec::new();
    let mut total_added = 0u64;
    let mut total_removed = 0u64;
    for line in String::from_utf8_lossy(&status_out.stdout).lines() {
        if line.len() < 4 {
            continue;
        }
        let code = line[..2].trim().to_string();
        let raw_path = line[3..].trim();
        let path = raw_path
            .rsplit_once(" -> ")
            .map(|(_, dest)| dest)
            .unwrap_or(raw_path)
            .trim_matches('"')
            .to_string();
        let untracked = code == "??";
        let (added, removed) = if untracked {
            let full = Path::new(&repo_root).join(&path);
            let lines = fs::read_to_string(&full)
                .map(|s| s.lines().count() as u64)
                .unwrap_or(0);
            (lines, 0)
        } else {
            numstats.get(&path).copied().unwrap_or((0, 0))
        };
        total_added = total_added.saturating_add(added);
        total_removed = total_removed.saturating_add(removed);
        files.push(GitFileChange {
            path,
            status: if untracked { "U".into() } else { code },
            added,
            removed,
            untracked,
        });
    }

    Ok(GitStatusResult {
        is_repo: true,
        branch,
        is_worktree,
        repo_root: Some(repo_root),
        files,
        total_added,
        total_removed,
        remote_degraded: false,
        reason: None,
    })
}

pub fn git_diff_local(cwd: &Path, file_path: Option<&str>, base: Option<&str>) -> Result<String> {
    let top_out = run_git(cwd, &["rev-parse", "--show-toplevel"])?;
    ensure!(top_out.status.success(), "当前目录不是 Git 仓库");
    let repo_root = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim());

    let mut args = vec!["diff", "--no-color"];
    if let Some(b) = base.map(str::trim).filter(|s| !s.is_empty()) {
        ensure!(
            b.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_./~^@".contains(&c)),
            "非法的 diff base 引用"
        );
        args.push(b);
    }
    let rel_str;
    if let Some(fp) = file_path.map(str::trim).filter(|s| !s.is_empty()) {
        let rel = validate_relative_plain_path(fp)?;
        rel_str = rel.to_string_lossy().into_owned();
        args.push("--");
        args.push(&rel_str);

        // If tracked diff is empty AND file is genuinely untracked, synthesize unified diff preview
        let out = run_git(&repo_root, &args)?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        if text.trim().is_empty() {
            let ls = run_git(&repo_root, &["ls-files", "--error-unmatch", "--", &rel_str])?;
            let is_untracked = !ls.status.success();
            if is_untracked {
                let full = ensure_no_symlink_components(&repo_root, &rel)?;
                if full.is_file() {
                    let raw = fs::read(&full)?;
                    let body = String::from_utf8_lossy(&raw[..raw.len().min(MAX_DIFF_BYTES)]);
                    let line_count = body.lines().count();
                    text.push_str(&format!(
                        "--- /dev/null\n+++ b/{rel_str}\n@@ -0,0 +1,{line_count} @@\n"
                    ));
                    for l in body.lines() {
                        text.push('+');
                        text.push_str(l);
                        text.push('\n');
                    }
                }
            }
        }
        if text.len() > MAX_DIFF_BYTES {
            text.truncate(MAX_DIFF_BYTES);
            text.push_str("\n... [diff truncated]");
        }
        return Ok(text);
    }

    let out = run_git(&repo_root, &args)?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    if text.len() > MAX_DIFF_BYTES {
        text.truncate(MAX_DIFF_BYTES);
        text.push_str("\n... [diff truncated]");
    }
    Ok(text)
}

pub fn git_revert_file_local(cwd: &Path, file_path: &str) -> Result<()> {
    let top_out = run_git(cwd, &["rev-parse", "--show-toplevel"])?;
    ensure!(top_out.status.success(), "当前目录不是 Git 仓库");
    let repo_root = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim());
    let rel = validate_relative_plain_path(file_path)?;
    let rel_str = rel.to_string_lossy().into_owned();

    let ls = run_git(&repo_root, &["ls-files", "--error-unmatch", "--", &rel_str])?;
    if ls.status.success() {
        let out = run_git(&repo_root, &["checkout", "HEAD", "--", &rel_str])?;
        if !out.status.success() {
            let out2 = run_git(&repo_root, &["checkout", "--", &rel_str])?;
            ensure!(
                out2.status.success(),
                "撤回文件失败: {}",
                String::from_utf8_lossy(&out2.stderr)
            );
        }
    } else {
        let full = ensure_no_symlink_components(&repo_root, &rel)?;
        if full.is_file() {
            fs::remove_file(&full)?;
        }
    }
    Ok(())
}

/// 严格按 `.worktreeinclude` 拷贝未追踪普通文件（拒绝 `..`、绝对路径与符号链接）。
pub fn copy_worktree_includes(repo_root: &Path, worktree_dir: &Path) -> Result<Vec<String>> {
    let include_file = repo_root.join(".worktreeinclude");
    let Ok(meta) = fs::symlink_metadata(&include_file) else {
        return Ok(Vec::new());
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&include_file)?;
    let mut copied = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Ok(rel) = validate_relative_plain_path(trimmed) else {
            log::warn!("[worktree] 跳过非法 .worktreeinclude 路径: {trimmed}");
            continue;
        };
        let Ok(src) = ensure_no_symlink_components(repo_root, &rel) else {
            log::warn!("[worktree] 拒绝符号链接 .worktreeinclude 路径: {trimmed}");
            continue;
        };
        let Ok(src_meta) = fs::symlink_metadata(&src) else {
            continue;
        };
        if src_meta.file_type().is_symlink() || !src_meta.is_file() {
            continue;
        }
        let dst = worktree_dir.join(&rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&src, &dst)?;
        copied.push(rel.to_string_lossy().into_owned());
    }
    Ok(copied)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedWorktree {
    pub worktree_path: String,
    pub branch: String,
    pub repo_root: String,
    pub copied_includes: Vec<String>,
}

/// 在 `$XDG_DATA_HOME/ewe/worktrees/<repo-blake3-8>/<slug>` 创建外置隔离 Git Worktree。
pub fn create_external_worktree(
    data_dir: &Path,
    repo_path: &Path,
    slug: Option<&str>,
    base_branch: Option<&str>,
) -> Result<CreatedWorktree> {
    let top_out = run_git(repo_path, &["rev-parse", "--show-toplevel"])?;
    ensure!(top_out.status.success(), "目标目录不是 Git 仓库，无法创建 Worktree");
    let repo_root = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim())
        .canonicalize()
        .unwrap_or_else(|_| repo_path.to_path_buf());

    let repo_hash = blake3::hash(repo_root.to_string_lossy().as_bytes())
        .to_hex()
        .to_string();
    let short_hash = &repo_hash[..8];
    let base_slug = sanitize_slug(slug.unwrap_or("session"));
    let wt_parent = data_dir.join("worktrees").join(short_hash);
    fs::create_dir_all(&wt_parent)?;

    let mut final_slug = base_slug.clone();
    let mut suffix = 1u32;
    while wt_parent.join(&final_slug).exists() {
        suffix += 1;
        final_slug = format!("{base_slug}-{suffix}");
    }
    let worktree_dir = wt_parent.join(&final_slug);
    let branch_name = format!("ewe/{final_slug}");

    let mut args = vec![
        "worktree",
        "add",
        "-b",
        &branch_name,
        worktree_dir
            .to_str()
            .context("worktree 路径包含非 UTF-8 字符")?,
    ];
    let base_ref;
    if let Some(b) = base_branch.map(str::trim).filter(|s| !s.is_empty()) {
        base_ref = b.to_string();
        args.push(&base_ref);
    }
    let out = run_git(&repo_root, &args)?;
    ensure!(
        out.status.success(),
        "创建 Git Worktree 失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let copied_includes = copy_worktree_includes(&repo_root, &worktree_dir)?;
    Ok(CreatedWorktree {
        worktree_path: worktree_dir.to_string_lossy().into_owned(),
        branch: branch_name,
        repo_root: repo_root.to_string_lossy().into_owned(),
        copied_includes,
    })
}

pub fn remove_external_worktree(worktree_path: &Path, force: bool) -> Result<()> {
    ensure!(worktree_path.is_dir(), "Worktree 目录不存在");
    if !force {
        let status = run_git(worktree_path, &["status", "--porcelain=v1"])?;
        ensure!(
            status.status.success()
                && String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "Worktree 存在未提交变更，拒绝静默删除（请先提交、合并或显式强制删除）"
        );
    }
    let common_out = run_git(worktree_path, &["rev-parse", "--git-common-dir"])?;
    ensure!(common_out.status.success(), "无法解析 Worktree 所属主仓库");
    let common = PathBuf::from(String::from_utf8_lossy(&common_out.stdout).trim());
    let common_abs = if common.is_absolute() {
        common
    } else {
        worktree_path.join(common)
    };
    let main_repo = common_abs
        .parent()
        .context("无法定位主仓库根目录")?
        .to_path_buf();

    let wt_str = worktree_path
        .to_str()
        .context("Worktree 路径无效")?;
    let args: Vec<&str> = if force {
        vec!["worktree", "remove", "--force", wt_str]
    } else {
        vec!["worktree", "remove", wt_str]
    };
    let out = run_git(&main_repo, &args)?;
    ensure!(
        out.status.success(),
        "清理 Git Worktree 失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

pub struct GitModule {
    data_dir: PathBuf,
    bridge: Option<Arc<dyn Bridge>>,
}

impl GitModule {
    pub fn new(data_dir: PathBuf, bridge: Option<Arc<dyn Bridge>>) -> Self {
        Self { data_dir, bridge }
    }
}

impl HostModule for GitModule {
    fn name(&self) -> &'static str {
        "git"
    }

    fn register(&self, reg: &mut HostRegistry) {
        // 1. v1.git.status
        {
            let bridge = self.bridge.clone();
            reg.register_method(
                host_methods::GIT_STATUS,
                Arc::new(move |payload| {
                    let bridge = bridge.clone();
                    Box::pin(async move {
                        let cwd = payload["cwd"].as_str().unwrap_or("").trim().to_string();
                        let machine = payload["machineId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != "local")
                            .map(str::to_string);
                        if let Some(mid) = machine {
                            if let Some(br) = bridge
                                && let Ok(res) = br
                                    .rpc("git.status", json!({ "machine": mid, "cwd": cwd }))
                                    .await
                            {
                                return Ok(res);
                            }
                            return Ok(json!(GitStatusResult {
                                is_repo: false,
                                branch: None,
                                is_worktree: false,
                                repo_root: None,
                                files: Vec::new(),
                                total_added: 0,
                                total_removed: 0,
                                remote_degraded: true,
                                reason: Some(
                                    "目标远程节点暂未开放 Git Diff RPC，仅展示 Agent 统计".into()
                                ),
                            }));
                        }
                        if cwd.is_empty() {
                            return Ok(json!(GitStatusResult {
                                is_repo: false,
                                branch: None,
                                is_worktree: false,
                                repo_root: None,
                                files: Vec::new(),
                                total_added: 0,
                                total_removed: 0,
                                remote_degraded: false,
                                reason: Some("未绑定工作目录".into()),
                            }));
                        }
                        let res = git_status_local(Path::new(&cwd))?;
                        Ok(json!(res))
                    })
                }),
            );
        }

        // 2. v1.git.diff
        {
            let bridge = self.bridge.clone();
            reg.register_method(
                host_methods::GIT_DIFF,
                Arc::new(move |payload| {
                    let bridge = bridge.clone();
                    Box::pin(async move {
                        let cwd = payload["cwd"].as_str().context("缺少 cwd")?;
                        let path = payload["path"].as_str();
                        let base = payload["base"].as_str();
                        let machine = payload["machineId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != "local");
                        if let Some(mid) = machine {
                            if let Some(br) = bridge
                                && let Ok(res) = br
                                    .rpc(
                                        "git.diff",
                                        json!({ "machine": mid, "cwd": cwd, "path": path, "base": base }),
                                    )
                                    .await
                            {
                                return Ok(res);
                            }
                            return Ok(json!({
                                "diff": "",
                                "remoteDegraded": true,
                                "reason": "目标远程节点暂未开放 Git Diff RPC"
                            }));
                        }
                        let diff = git_diff_local(Path::new(cwd), path, base)?;
                        Ok(json!({ "diff": diff, "remoteDegraded": false }))
                    })
                }),
            );
        }

        // 3. v1.git.revert_file
        {
            reg.register_method(
                host_methods::GIT_REVERT_FILE,
                Arc::new(move |payload| {
                    Box::pin(async move {
                        let cwd = payload["cwd"].as_str().context("缺少 cwd")?;
                        let path = payload["path"].as_str().context("缺少 path")?;
                        git_revert_file_local(Path::new(cwd), path)?;
                        Ok(json!({ "ok": true, "reverted": path }))
                    })
                }),
            );
        }

        // 4. v1.git.worktree.create
        {
            let data_dir = self.data_dir.clone();
            reg.register_method(
                host_methods::GIT_WORKTREE_CREATE,
                Arc::new(move |payload| {
                    let data_dir = data_dir.clone();
                    Box::pin(async move {
                        let repo_path = payload["repoPath"]
                            .as_str()
                            .or_else(|| payload["cwd"].as_str())
                            .context("缺少 repoPath")?;
                        let slug = payload["slug"].as_str();
                        let base_branch = payload["baseBranch"].as_str();
                        let created = create_external_worktree(
                            &data_dir,
                            Path::new(repo_path),
                            slug,
                            base_branch,
                        )?;
                        Ok(json!(created))
                    })
                }),
            );
        }

        // 5. v1.git.worktree.remove
        {
            reg.register_method(
                host_methods::GIT_WORKTREE_REMOVE,
                Arc::new(move |payload| {
                    Box::pin(async move {
                        let wt = payload["worktreePath"]
                            .as_str()
                            .or_else(|| payload["cwd"].as_str())
                            .context("缺少 worktreePath")?;
                        let force = payload["force"].as_bool().unwrap_or(false);
                        remove_external_worktree(Path::new(wt), force)?;
                        Ok(json!({ "ok": true, "removed": wt }))
                    })
                }),
            );
        }

        // 6. v1.fs.agents_md.get / set（Code Details 面板内联查看/编辑 AGENTS.md）
        {
            reg.register_method(
                host_methods::FS_AGENTS_MD_GET,
                Arc::new(move |payload| {
                    Box::pin(async move {
                        let cwd = payload["cwd"].as_str().context("缺少 cwd")?;
                        let root = Path::new(cwd);
                        ensure!(root.is_dir(), "工作目录不存在");
                        let file = root.join("AGENTS.md");
                        let exists = file.is_file();
                        let content = if exists {
                            let meta = fs::symlink_metadata(&file)?;
                            ensure!(!meta.file_type().is_symlink(), "拒绝符号链接 AGENTS.md");
                            let bytes = fs::read(&file)?;
                            String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_AGENTS_MD_BYTES)])
                                .into_owned()
                        } else {
                            String::new()
                        };
                        Ok(json!({
                            "path": file.to_string_lossy().into_owned(),
                            "exists": exists,
                            "content": content,
                        }))
                    })
                }),
            );
        }

        {
            reg.register_method(
                host_methods::FS_AGENTS_MD_SET,
                Arc::new(move |payload| {
                    Box::pin(async move {
                        let cwd = payload["cwd"].as_str().context("缺少 cwd")?;
                        let content = payload["content"].as_str().context("缺少 content")?;
                        ensure!(
                            content.len() <= MAX_AGENTS_MD_BYTES,
                            "AGENTS.md 内容超过上限"
                        );
                        let root = Path::new(cwd);
                        ensure!(root.is_dir(), "工作目录不存在");
                        let file = root.join("AGENTS.md");
                        if let Ok(meta) = fs::symlink_metadata(&file) {
                            ensure!(!meta.file_type().is_symlink(), "拒绝写入符号链接 AGENTS.md");
                        }
                        write_atomic(&file, content.as_bytes())?;
                        Ok(json!({ "ok": true, "path": file.to_string_lossy().into_owned() }))
                    })
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_temp_git_repo(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ewe-git-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "ewe")
                .env("GIT_AUTHOR_EMAIL", "ewe@example.com")
                .env("GIT_COMMITTER_NAME", "ewe")
                .env("GIT_COMMITTER_EMAIL", "ewe@example.com")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-b", "main"]);
        fs::write(dir.join("README.md"), "hello\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "init"]);
        dir
    }

    #[test]
    fn external_worktrees_isolate_parallel_threads_and_sanitize_worktreeinclude() {
        let repo = init_temp_git_repo("wt-iso");
        let data_dir = repo.with_extension("data");
        fs::create_dir_all(&data_dir).unwrap();

        // Prepare .worktreeinclude with valid relative file, traversal, absolute path, and symlink
        fs::write(repo.join(".env.local"), "PORT=3000\n").unwrap();
        fs::write(
            repo.join(".worktreeinclude"),
            ".env.local\n../escape.txt\n/etc/passwd\nlink.env\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(repo.join(".env.local"), repo.join("link.env")).unwrap();

        let wt1 = create_external_worktree(&data_dir, &repo, Some("feat-a"), None).unwrap();
        let wt2 = create_external_worktree(&data_dir, &repo, Some("feat-b"), None).unwrap();

        assert_ne!(wt1.worktree_path, wt2.worktree_path);
        assert!(wt1.worktree_path.starts_with(data_dir.join("worktrees").to_string_lossy().as_ref()));
        assert_eq!(wt1.copied_includes, vec![".env.local".to_string()]);
        assert!(Path::new(&wt1.worktree_path).join(".env.local").is_file());
        assert!(!Path::new(&wt1.worktree_path).join("link.env").exists());

        // Edits in wt1 do NOT pollute wt2 or main repo
        fs::write(Path::new(&wt1.worktree_path).join("README.md"), "modified-in-wt1\n").unwrap();
        let main_st = git_status_local(&repo).unwrap();
        assert!(
            !main_st.files.iter().any(|f| f.path == "README.md"),
            "main repo README must remain untouched"
        );
        let wt1_st = git_status_local(Path::new(&wt1.worktree_path)).unwrap();
        assert!(wt1_st.is_worktree);
        assert!(wt1_st.files.iter().any(|f| f.path == "README.md"));

        // Dirty worktree refuses silent removal when force=false
        assert!(remove_external_worktree(Path::new(&wt1.worktree_path), false).is_err());

        // Revert file restores clean state, then removal succeeds
        git_revert_file_local(Path::new(&wt1.worktree_path), "README.md").unwrap();
        assert!(git_revert_file_local(Path::new(&wt1.worktree_path), "../outside").is_err());
        let diff_after = git_diff_local(Path::new(&wt1.worktree_path), Some("README.md"), None).unwrap();
        assert!(diff_after.trim().is_empty());

        remove_external_worktree(Path::new(&wt1.worktree_path), true).unwrap();
        remove_external_worktree(Path::new(&wt2.worktree_path), true).unwrap();
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&data_dir);
    }
}
