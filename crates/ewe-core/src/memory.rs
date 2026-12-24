//! T7：项目级结构化长期记忆（无向量库、可溯源、可裁剪）与 Dreaming 重写式候选整理存储。
//!
//! 职责边界：
//! - 按项目原子持久化到 `<state_dir>/memory/<project_id>.json`（单项目上限 150 条）
//! - 两级加载：默认仅向模型注入精简单行索引 `slug [kind] — line (YYYY-MM-DD)`，按需再展开 `body`
//! - 整批校验原子维护（`add / update / delete` 任一校验失败则整体拒绝、不脏写）
//! - Dreaming 候选整理：候选产物单独写入 `<project_id>.candidate.json`，绝不原地覆盖主存储，
//!   需经人工审阅 diff 后显式 `apply` 或 `discard`

use crate::{
    copy_store::write_atomic,
    host::{HostModule, HostRegistry, host_methods},
    snapshot::{LiveSnapshotStore, topics},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MEMORY_SCHEMA_VERSION: u32 = 1;
pub const MEMORY_MAX_ENTRIES: usize = 150;
pub const MEMORY_SCOPE_GLOBAL: &str = "global";
pub const MEMORY_SCOPE_EWE: &str = "ewe";
pub const SLUG_MAX_LEN: usize = 48;
pub const LINE_MAX_CHARS: usize = 120;
pub const BODY_MAX_CHARS: usize = 2_000;
pub const ARCHIVE_BODY_MAX_CHARS: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Decision,
    Fact,
    Lesson,
    Archive,
}

impl MemoryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Fact => "fact",
            Self::Lesson => "lesson",
            Self::Archive => "archive",
        }
    }

    pub fn body_limit(self) -> usize {
        match self {
            Self::Archive => ARCHIVE_BODY_MAX_CHARS,
            _ => BODY_MAX_CHARS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySource {
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEntry {
    pub slug: String,
    pub kind: MemoryKind,
    pub line: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<MemorySource>,
    #[serde(default)]
    pub updated: u64,
}

impl MemoryEntry {
    pub fn to_index_item(&self) -> MemoryIndexItem {
        MemoryIndexItem {
            slug: self.slug.clone(),
            kind: self.kind,
            line: self.line.clone(),
            updated: self.updated,
            date: format_unix_date(self.updated),
        }
    }

    /// 渲染供模型两级加载使用的单行索引：`slug [kind] — line (YYYY-MM-DD)`
    pub fn format_index_line(&self) -> String {
        format!(
            "{} [{}] — {} ({})",
            self.slug,
            self.kind.as_str(),
            self.line,
            format_unix_date(self.updated)
        )
    }

    fn content_eq(&self, other: &Self) -> bool {
        self.slug == other.slug
            && self.kind == other.kind
            && self.line == other.line
            && self.body == other.body
            && self.source == other.source
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryIndexItem {
    pub slug: String,
    pub kind: MemoryKind,
    pub line: String,
    pub updated: u64,
    pub date: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryStoreFile {
    pub version: u32,
    pub project_id: String,
    pub updated_at: u64,
    #[serde(default)]
    pub entries: Vec<MemoryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCandidateFile {
    pub version: u32,
    pub project_id: String,
    pub created_at: u64,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default)]
    pub entries: Vec<MemoryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MemoryOp {
    Add {
        slug: String,
        kind: MemoryKind,
        line: String,
        body: String,
        #[serde(default)]
        source: Option<MemorySource>,
    },
    Update {
        slug: String,
        #[serde(default)]
        kind: Option<MemoryKind>,
        #[serde(default)]
        line: Option<String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        source: Option<Option<MemorySource>>,
    },
    Delete {
        slug: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryDiffPair {
    pub slug: String,
    pub before: MemoryEntry,
    pub after: MemoryEntry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCandidateDiff {
    pub project_id: String,
    pub has_candidate: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    pub current_count: usize,
    pub candidate_count: usize,
    pub added: Vec<MemoryEntry>,
    pub updated: Vec<MemoryDiffPair>,
    pub removed: Vec<MemoryEntry>,
    pub unchanged_count: usize,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Howard Hinnant 算法：将 Unix 秒转为 UTC `YYYY-MM-DD`，零额外依赖。
pub fn format_unix_date(ts: u64) -> String {
    let z = (ts / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}")
}

pub fn validate_project_id(project_id: &str) -> Result<()> {
    ensure!(
        !project_id.is_empty()
            && project_id.len() <= 96
            && project_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "非法的 project_id: {project_id}"
    );
    Ok(())
}

pub fn validate_slug(slug: &str) -> Result<()> {
    ensure!(
        !slug.is_empty() && slug.len() <= SLUG_MAX_LEN,
        "slug 长度必须在 1..={SLUG_MAX_LEN} 之间: {slug}"
    );
    ensure!(
        !slug.starts_with('-') && !slug.ends_with('-') && !slug.contains("--"),
        "slug 必须为合法 kebab-case（不能以 '-' 开头/结尾或含 '--'）: {slug}"
    );
    ensure!(
        slug.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "slug 仅允许小写字母、数字与 '-'（kebab-case）: {slug}"
    );
    Ok(())
}

pub fn validate_entry(entry: &MemoryEntry) -> Result<()> {
    validate_slug(&entry.slug)?;
    let line = entry.line.trim();
    ensure!(!line.is_empty(), "memory `{}` 的 line 不能为空", entry.slug);
    ensure!(
        !line.contains('\n') && !line.contains('\r'),
        "memory `{}` 的 line 必须为单行",
        entry.slug
    );
    ensure!(
        line.chars().count() <= LINE_MAX_CHARS,
        "memory `{}` 的 line 超过 {LINE_MAX_CHARS} 字符上限",
        entry.slug
    );
    let body_limit = entry.kind.body_limit();
    ensure!(
        entry.body.chars().count() <= body_limit,
        "memory `{}` ({}) 的 body 超过 {body_limit} 字符上限",
        entry.slug,
        entry.kind.as_str()
    );
    if let Some(ref src) = entry.source {
        ensure!(
            !src.conversation_id.trim().is_empty(),
            "memory `{}` 的 source.conversationId 不能为空",
            entry.slug
        );
    }
    Ok(())
}

fn validate_entries(entries: &[MemoryEntry]) -> Result<()> {
    ensure!(
        entries.len() <= MEMORY_MAX_ENTRIES,
        "单个项目 Memory 条数超过上限 {MEMORY_MAX_ENTRIES}（当前 {}）",
        entries.len()
    );
    let mut seen = HashSet::with_capacity(entries.len());
    for entry in entries {
        validate_entry(entry)?;
        ensure!(
            seen.insert(entry.slug.as_str()),
            "存在重复的 memory slug: {}",
            entry.slug
        );
    }
    Ok(())
}

fn in_process_scope_mutex(lock_path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap();
    Arc::clone(
        guard
            .entry(lock_path.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

#[derive(Debug, Clone)]
pub struct MemoryStore {
    dir: PathBuf,
}

impl MemoryStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join("memory"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn main_path(&self, project_id: &str) -> Result<PathBuf> {
        validate_project_id(project_id)?;
        Ok(self.dir.join(format!("{project_id}.json")))
    }

    fn candidate_path(&self, project_id: &str) -> Result<PathBuf> {
        validate_project_id(project_id)?;
        Ok(self.dir.join(format!("{project_id}.candidate.json")))
    }

    /// 按作用域串行化读写修改：先获取进程内每作用域互斥锁，再获取 OS 级独占文件锁（`flock`/`LockFileEx`），
    /// 防止多子代理进程或宿主多线程并发写入互相覆盖。
    fn with_scope_lock<T>(
        &self,
        project_id: &str,
        f: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        validate_project_id(project_id)?;
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("创建 Memory 目录失败: {}", self.dir.display()))?;
        let canonical_dir = self.dir.canonicalize().unwrap_or_else(|_| self.dir.clone());
        let lock_path = canonical_dir.join(format!(".{project_id}.lock"));
        let mutex = in_process_scope_mutex(&lock_path);
        let _mem_guard = mutex.lock().unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("打开 Memory 作用域锁失败: {}", lock_path.display()))?;
        file.lock()
            .with_context(|| format!("获取 Memory 作用域文件锁失败: {}", lock_path.display()))?;
        let res = f();
        let _ = file.unlock();
        res
    }

    pub fn load(&self, project_id: &str) -> Result<Vec<MemoryEntry>> {
        let path = self.main_path(project_id)?;
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("读取项目 Memory 失败: {}", path.display()));
            }
        };
        let file: MemoryStoreFile = serde_json::from_str(&raw)
            .with_context(|| format!("解析项目 Memory JSON 失败: {}", path.display()))?;
        Ok(file.entries)
    }

    fn save_entries(&self, project_id: &str, entries: Vec<MemoryEntry>) -> Result<MemoryStoreFile> {
        validate_entries(&entries)?;
        let path = self.main_path(project_id)?;
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("创建 Memory 目录失败: {}", self.dir.display()))?;
        let file = MemoryStoreFile {
            version: MEMORY_SCHEMA_VERSION,
            project_id: project_id.to_string(),
            updated_at: now_secs(),
            entries,
        };
        let bytes = serde_json::to_vec_pretty(&file)?;
        write_atomic(&path, &bytes)?;
        Ok(file)
    }

    pub fn index(&self, project_id: &str) -> Result<Vec<MemoryIndexItem>> {
        let entries = self.load(project_id)?;
        Ok(entries.iter().map(MemoryEntry::to_index_item).collect())
    }

    /// 供 `AgentModule` 注入到 `prompt_sections` 的单作用域 L1 索引块；无条目时返回 `None`。
    pub fn format_prompt_index(&self, scope: &str) -> Option<String> {
        let entries = self.load(scope).ok()?;
        if entries.is_empty() {
            return None;
        }
        let header = match scope {
            MEMORY_SCOPE_GLOBAL => format!(
                "[Global Memory Index ({}/{MEMORY_MAX_ENTRIES}) — use `ewe memory get --scope global --slug <slug>` to expand details]",
                entries.len()
            ),
            MEMORY_SCOPE_EWE => format!(
                "[ewe Studio Memory Index ({}/{MEMORY_MAX_ENTRIES}) — use `ewe memory get --scope ewe --slug <slug>` to expand details]",
                entries.len()
            ),
            pid => format!(
                "[Project Memory Index: {pid} ({}/{MEMORY_MAX_ENTRIES}) — use `ewe memory get --scope {pid} --slug <slug>` to expand details]",
                entries.len()
            ),
        };
        let mut out = format!("{header}\n");
        for entry in &entries {
            out.push_str("- ");
            out.push_str(&entry.format_index_line());
            out.push('\n');
        }
        Some(out.trim_end().to_string())
    }

    /// 按“通用底色（global）+ 当前场景（@ewe / 绑定项目）”顺序组合注入非空 L1 索引，自动去重。
    pub fn format_prompt_index_for_scopes(
        &self,
        project_id: Option<&str>,
        is_ewe_bot: bool,
    ) -> Option<String> {
        let mut scopes: Vec<&str> = vec![MEMORY_SCOPE_GLOBAL];
        if is_ewe_bot {
            scopes.push(MEMORY_SCOPE_EWE);
        }
        if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty())
            && !scopes.contains(&pid)
        {
            scopes.push(pid);
        }
        let sections: Vec<String> = scopes
            .into_iter()
            .filter_map(|scope| self.format_prompt_index(scope))
            .collect();
        if sections.is_empty() {
            None
        } else {
            Some(sections.join("\n\n"))
        }
    }

    pub fn get(&self, project_id: &str, slugs: Option<&[String]>) -> Result<Vec<MemoryEntry>> {
        let entries = self.load(project_id)?;
        let Some(slugs) = slugs else {
            return Ok(entries);
        };
        let mut by_slug: BTreeMap<String, MemoryEntry> = entries
            .into_iter()
            .map(|e| (e.slug.clone(), e))
            .collect();
        let mut selected = Vec::with_capacity(slugs.len());
        for slug in slugs {
            if let Some(entry) = by_slug.remove(slug) {
                selected.push(entry);
            }
        }
        Ok(selected)
    }

    /// 整批校验原子维护：任一操作无效或超上限则拒绝整批，主存储保持不变。
    pub fn apply_batch(&self, project_id: &str, ops: Vec<MemoryOp>) -> Result<Vec<MemoryEntry>> {
        validate_project_id(project_id)?;
        ensure!(!ops.is_empty(), "ops 不能为空");
        self.with_scope_lock(project_id, || {
            let mut next = self.load(project_id)?;
            let ts = now_secs();

            for op in ops {
                match op {
                    MemoryOp::Add {
                        slug,
                        kind,
                        line,
                        body,
                        source,
                    } => {
                        ensure!(
                            !next.iter().any(|e| e.slug == slug),
                            "slug 已存在，无法重复 add: {slug}"
                        );
                        let entry = MemoryEntry {
                            slug,
                            kind,
                            line: line.trim().to_string(),
                            body,
                            source,
                            updated: ts,
                        };
                        validate_entry(&entry)?;
                        next.push(entry);
                    }
                    MemoryOp::Update {
                        slug,
                        kind,
                        line,
                        body,
                        source,
                    } => {
                        let Some(existing) = next.iter_mut().find(|e| e.slug == slug) else {
                            bail!("要更新的 slug 不存在: {slug}");
                        };
                        if let Some(k) = kind {
                            existing.kind = k;
                        }
                        if let Some(l) = line {
                            existing.line = l.trim().to_string();
                        }
                        if let Some(b) = body {
                            existing.body = b;
                        }
                        if let Some(s) = source {
                            existing.source = s;
                        }
                        existing.updated = ts;
                        validate_entry(existing)?;
                    }
                    MemoryOp::Delete { slug } => {
                        let before = next.len();
                        next.retain(|e| e.slug != slug);
                        ensure!(next.len() < before, "要删除的 slug 不存在: {slug}");
                    }
                }
            }

            validate_entries(&next)?;
            let saved = self.save_entries(project_id, next)?;
            Ok(saved.entries)
        })
    }

    // ── Dreaming（重写式候选整理）原语：输入永不修改，产物单独落盘待人工审查 ──

    pub fn has_candidate(&self, project_id: &str) -> bool {
        self.candidate_path(project_id)
            .map(|p| p.is_file())
            .unwrap_or(false)
    }

    pub fn load_candidate(&self, project_id: &str) -> Result<Option<MemoryCandidateFile>> {
        let path = self.candidate_path(project_id)?;
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("读取候选 Memory 失败: {}", path.display()));
            }
        };
        let file: MemoryCandidateFile = serde_json::from_str(&raw)
            .with_context(|| format!("解析候选 Memory JSON 失败: {}", path.display()))?;
        Ok(Some(file))
    }

    pub fn save_candidate(
        &self,
        project_id: &str,
        mut entries: Vec<MemoryEntry>,
        summary: String,
        instructions: Option<String>,
    ) -> Result<MemoryCandidateDiff> {
        validate_project_id(project_id)?;
        let ts = now_secs();
        for entry in &mut entries {
            entry.line = entry.line.trim().to_string();
            if entry.updated == 0 {
                entry.updated = ts;
            }
        }
        validate_entries(&entries)?;

        self.with_scope_lock(project_id, || {
            let path = self.candidate_path(project_id)?;
            fs::create_dir_all(&self.dir)
                .with_context(|| format!("创建 Memory 目录失败: {}", self.dir.display()))?;
            let file = MemoryCandidateFile {
                version: MEMORY_SCHEMA_VERSION,
                project_id: project_id.to_string(),
                created_at: ts,
                summary: summary.trim().to_string(),
                instructions: instructions
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                entries,
            };
            let bytes = serde_json::to_vec_pretty(&file)?;
            write_atomic(&path, &bytes)?;
            self.diff_candidate(project_id)
        })
    }

    pub fn diff_candidate(&self, project_id: &str) -> Result<MemoryCandidateDiff> {
        let current = self.load(project_id)?;
        let Some(candidate) = self.load_candidate(project_id)? else {
            return Ok(MemoryCandidateDiff {
                project_id: project_id.to_string(),
                has_candidate: false,
                summary: String::new(),
                instructions: None,
                created_at: None,
                current_count: current.len(),
                candidate_count: 0,
                added: Vec::new(),
                updated: Vec::new(),
                removed: Vec::new(),
                unchanged_count: current.len(),
            });
        };

        let cur_map: BTreeMap<&str, &MemoryEntry> =
            current.iter().map(|e| (e.slug.as_str(), e)).collect();
        let cand_map: BTreeMap<&str, &MemoryEntry> = candidate
            .entries
            .iter()
            .map(|e| (e.slug.as_str(), e))
            .collect();

        let mut added = Vec::new();
        let mut updated = Vec::new();
        let mut unchanged_count = 0usize;
        for entry in &candidate.entries {
            match cur_map.get(entry.slug.as_str()) {
                None => added.push(entry.clone()),
                Some(prev) if prev.content_eq(entry) => unchanged_count += 1,
                Some(prev) => updated.push(MemoryDiffPair {
                    slug: entry.slug.clone(),
                    before: (*prev).clone(),
                    after: entry.clone(),
                }),
            }
        }
        let mut removed = Vec::new();
        for entry in &current {
            if !cand_map.contains_key(entry.slug.as_str()) {
                removed.push(entry.clone());
            }
        }

        Ok(MemoryCandidateDiff {
            project_id: project_id.to_string(),
            has_candidate: true,
            summary: candidate.summary,
            instructions: candidate.instructions,
            created_at: Some(candidate.created_at),
            current_count: current.len(),
            candidate_count: candidate.entries.len(),
            added,
            updated,
            removed,
            unchanged_count,
        })
    }

    /// 经人工确认后，用候选 store 原子替换主存储，并清理候选文件。
    pub fn apply_candidate(&self, project_id: &str) -> Result<Vec<MemoryEntry>> {
        self.with_scope_lock(project_id, || {
            let Some(candidate) = self.load_candidate(project_id)? else {
                bail!("项目 `{project_id}` 不存在待应用的候选 Memory");
            };
            let saved = self.save_entries(project_id, candidate.entries)?;
            let cand_path = self.candidate_path(project_id)?;
            if cand_path.is_file() {
                let _ = fs::remove_file(&cand_path);
            }
            Ok(saved.entries)
        })
    }

    pub fn discard_candidate(&self, project_id: &str) -> Result<bool> {
        self.with_scope_lock(project_id, || {
            let path = self.candidate_path(project_id)?;
            if !path.is_file() {
                return Ok(false);
            }
            fs::remove_file(&path)?;
            Ok(true)
        })
    }

    /// 列出已有主存储或候选存储的项目 ID 摘要（供快照广播与 UI 同步使用）。
    pub fn summary_map(&self) -> BTreeMap<String, Value> {
        let mut project_ids: HashSet<String> = HashSet::new();
        if let Ok(rd) = fs::read_dir(&self.dir) {
            for entry in rd.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if let Some(pid) = name.strip_suffix(".candidate.json") {
                    if validate_project_id(pid).is_ok() {
                        project_ids.insert(pid.to_string());
                    }
                } else if let Some(pid) = name.strip_suffix(".json") {
                    if validate_project_id(pid).is_ok() {
                        project_ids.insert(pid.to_string());
                    }
                }
            }
        }
        let mut out = BTreeMap::new();
        for pid in project_ids {
            let count = self.load(&pid).map(|v| v.len()).unwrap_or(0);
            let has_candidate = self.has_candidate(&pid);
            out.insert(
                pid,
                json!({
                    "count": count,
                    "limit": MEMORY_MAX_ENTRIES,
                    "hasCandidate": has_candidate,
                }),
            );
        }
        out
    }
}

/// 在锁外完成 Memory 目录扫描与解析，生成 `topics::MEMORY` 快照值。
pub fn build_memory_snapshot(store: &MemoryStore) -> Value {
    json!({
        "projects": store.summary_map(),
        "updatedAt": now_secs(),
    })
}

/// 将各项目 Memory 摘要同步写入 `LiveSnapshotStore`（`topics::MEMORY`）。
/// 注意：同步调用方应优先先调用 `build_memory_snapshot` 再锁 `snapshots` 发布，避免持锁执行磁盘遍历。
pub fn sync_memory_snapshot(store: &MemoryStore, snapshots: &mut LiveSnapshotStore) -> Value {
    let val = build_memory_snapshot(store);
    snapshots.publish(topics::MEMORY, val.clone());
    val
}

/// 在 `spawn_blocking` 中完成磁盘遍历，再短暂获取 `snapshots` 锁发布快照。
pub async fn refresh_memory_snapshot(
    store: Arc<MemoryStore>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
) -> Result<Value> {
    let val = tokio::task::spawn_blocking(move || build_memory_snapshot(&store))
        .await
        .context("刷新 Memory 快照任务异常中断")?;
    snapshots.lock().unwrap().publish(topics::MEMORY, val.clone());
    Ok(val)
}

pub struct MemoryModule {
    store: Arc<MemoryStore>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
}

impl MemoryModule {
    pub fn new(
        store: Arc<MemoryStore>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            store,
            snapshots,
            on_changed,
        }
    }
}

fn payload_scope(payload: &Value) -> Result<&str> {
    payload["scope"]
        .as_str()
        .or_else(|| payload["projectId"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("缺少 payload.scope / payload.projectId")
}

impl HostModule for MemoryModule {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn register(&self, reg: &mut HostRegistry) {
        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::MEMORY_INDEX,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    Box::pin(async move {
                        let project_id = payload_scope(&payload)?;
                        let items = store.index(project_id)?;
                        Ok(json!({
                            "scope": project_id,
                            "projectId": project_id,
                            "count": items.len(),
                            "limit": MEMORY_MAX_ENTRIES,
                            "hasCandidate": store.has_candidate(project_id),
                            "items": items,
                        }))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::MEMORY_GET,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    Box::pin(async move {
                        let project_id = payload_scope(&payload)?;
                        let slugs: Option<Vec<String>> = if let Some(s) = payload["slug"].as_str() {
                            Some(vec![s.to_string()])
                        } else if let Some(arr) = payload["slugs"].as_array() {
                            Some(
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect(),
                            )
                        } else {
                            None
                        };
                        let entries = store.get(project_id, slugs.as_deref())?;
                        Ok(json!({
                            "scope": project_id,
                            "projectId": project_id,
                            "count": entries.len(),
                            "limit": MEMORY_MAX_ENTRIES,
                            "hasCandidate": store.has_candidate(project_id),
                            "entries": entries,
                        }))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::MEMORY_MUTATE,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let project_id = payload_scope(&payload)?.to_string();
                        let ops: Vec<MemoryOp> = serde_json::from_value(payload["ops"].clone())
                            .context("解析 payload.ops 失败")?;
                        let pid_io = project_id.clone();
                        let (entries, snap_val) = tokio::task::spawn_blocking(move || {
                            let entries = store.apply_batch(&pid_io, ops)?;
                            let snap = build_memory_snapshot(&store);
                            Ok::<_, anyhow::Error>((entries, snap))
                        })
                        .await
                        .context("更新 Memory 任务异常中断")??;
                        let items: Vec<MemoryIndexItem> =
                            entries.iter().map(MemoryEntry::to_index_item).collect();
                        snapshots.lock().unwrap().publish(topics::MEMORY, snap_val);
                        on_changed();
                        Ok(json!({
                            "scope": project_id,
                            "projectId": project_id,
                            "count": entries.len(),
                            "limit": MEMORY_MAX_ENTRIES,
                            "items": items,
                            "entries": entries,
                        }))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::MEMORY_CANDIDATE_SAVE,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let project_id = payload_scope(&payload)?.to_string();
                        let entries: Vec<MemoryEntry> =
                            serde_json::from_value(payload["entries"].clone())
                                .context("解析 payload.entries 失败")?;
                        let summary = payload["summary"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        let instructions = payload["instructions"].as_str().map(str::to_string);
                        let (diff, snap_val) = tokio::task::spawn_blocking(move || {
                            let diff =
                                store.save_candidate(&project_id, entries, summary, instructions)?;
                            let snap = build_memory_snapshot(&store);
                            Ok::<_, anyhow::Error>((diff, snap))
                        })
                        .await
                        .context("保存候选 Memory 任务异常中断")??;
                        snapshots.lock().unwrap().publish(topics::MEMORY, snap_val);
                        on_changed();
                        Ok(json!(diff))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            reg.register_method(
                host_methods::MEMORY_CANDIDATE_GET,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    Box::pin(async move {
                        let project_id = payload_scope(&payload)?.to_string();
                        let diff =
                            tokio::task::spawn_blocking(move || store.diff_candidate(&project_id))
                                .await
                                .context("读取候选 Memory 任务异常中断")??;
                        Ok(json!(diff))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::MEMORY_CANDIDATE_APPLY,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let project_id = payload_scope(&payload)?.to_string();
                        let pid_io = project_id.clone();
                        let (entries, snap_val) = tokio::task::spawn_blocking(move || {
                            let entries = store.apply_candidate(&pid_io)?;
                            let snap = build_memory_snapshot(&store);
                            Ok::<_, anyhow::Error>((entries, snap))
                        })
                        .await
                        .context("应用候选 Memory 任务异常中断")??;
                        let items: Vec<MemoryIndexItem> =
                            entries.iter().map(MemoryEntry::to_index_item).collect();
                        snapshots.lock().unwrap().publish(topics::MEMORY, snap_val);
                        on_changed();
                        Ok(json!({
                            "scope": project_id,
                            "projectId": project_id,
                            "count": entries.len(),
                            "limit": MEMORY_MAX_ENTRIES,
                            "items": items,
                            "entries": entries,
                        }))
                    })
                }),
            );
        }

        {
            let store = Arc::clone(&self.store);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::MEMORY_CANDIDATE_DISCARD,
                Arc::new(move |payload| {
                    let store = Arc::clone(&store);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let project_id = payload_scope(&payload)?.to_string();
                        let pid_io = project_id.clone();
                        let (discarded, snap_val) = tokio::task::spawn_blocking(move || {
                            let discarded = store.discard_candidate(&pid_io)?;
                            let snap = build_memory_snapshot(&store);
                            Ok::<_, anyhow::Error>((discarded, snap))
                        })
                        .await
                        .context("丢弃候选 Memory 任务异常中断")??;
                        snapshots.lock().unwrap().publish(topics::MEMORY, snap_val);
                        on_changed();
                        Ok(json!({
                            "scope": project_id,
                            "projectId": project_id,
                            "discarded": discarded,
                        }))
                    })
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "ewe-memory-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_entry(slug: &str, kind: MemoryKind, line: &str, body: &str) -> MemoryEntry {
        MemoryEntry {
            slug: slug.to_string(),
            kind,
            line: line.to_string(),
            body: body.to_string(),
            source: Some(MemorySource {
                conversation_id: "conv-1".to_string(),
                message_id: Some("msg-1".to_string()),
                note: None,
            }),
            updated: 1_740_000_000,
        }
    }

    #[test]
    fn format_unix_date_matches_known_epoch() {
        assert_eq!(format_unix_date(0), "1970-01-01");
        assert_eq!(format_unix_date(1_704_067_200), "2024-01-01");
        assert_eq!(format_unix_date(1_740_000_000), "2025-02-19");
    }

    #[test]
    fn batch_crud_is_atomic_and_enforces_limits() {
        let dir = TestDir::new("batch");
        let store = MemoryStore::new(dir.path());

        let entries = store
            .apply_batch(
                "proj-ewe",
                vec![
                    MemoryOp::Add {
                        slug: "use-semantic-colors".into(),
                        kind: MemoryKind::Decision,
                        line: "Always use semantic theme colors in mods".into(),
                        body: "Avoid hardcoded hex colors so light/dark themes switch cleanly.".into(),
                        source: Some(MemorySource {
                            conversation_id: "c1".into(),
                            message_id: None,
                            note: Some("ui-spec".into()),
                        }),
                    },
                    MemoryOp::Add {
                        slug: "wrap-text-nodes".into(),
                        kind: MemoryKind::Lesson,
                        line: "Wrap text in <Text> inside <View>".into(),
                        body: "Raw text inside View renders empty on NSH Web.".into(),
                        source: None,
                    },
                ],
            )
            .unwrap();
        assert_eq!(entries.len(), 2);

        // 整批中包含非法 op 时，第一条合法更新也不会落盘
        let bad = store.apply_batch(
            "proj-ewe",
            vec![
                MemoryOp::Update {
                    slug: "use-semantic-colors".into(),
                    kind: None,
                    line: Some("Updated line that should roll back".into()),
                    body: None,
                    source: None,
                },
                MemoryOp::Add {
                    slug: "Invalid_Slug".into(),
                    kind: MemoryKind::Fact,
                    line: "Bad slug".into(),
                    body: "x".into(),
                    source: None,
                },
            ],
        );
        assert!(bad.is_err());
        let after_bad = store.load("proj-ewe").unwrap();
        assert_eq!(after_bad[0].line, "Always use semantic theme colors in mods");

        // 合法 update + delete
        let next = store
            .apply_batch(
                "proj-ewe",
                vec![
                    MemoryOp::Update {
                        slug: "use-semantic-colors".into(),
                        kind: None,
                        line: Some("Use theme() semantic colors in all mods".into()),
                        body: None,
                        source: None,
                    },
                    MemoryOp::Delete {
                        slug: "wrap-text-nodes".into(),
                    },
                ],
            )
            .unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].line, "Use theme() semantic colors in all mods");

        // Prompt L1 索引格式
        let prompt = store.format_prompt_index("proj-ewe").unwrap();
        assert!(prompt.contains("[Project Memory Index: proj-ewe (1/150)"));
        assert!(prompt.contains("use-semantic-colors [decision] — Use theme() semantic colors in all mods"));
    }

    #[test]
    fn enforces_max_150_entries_and_archive_body_limit() {
        let dir = TestDir::new("limits");
        let store = MemoryStore::new(dir.path());

        let ops: Vec<MemoryOp> = (0..MEMORY_MAX_ENTRIES)
            .map(|i| MemoryOp::Add {
                slug: format!("item-{i}"),
                kind: MemoryKind::Fact,
                line: format!("Fact {i}"),
                body: "short".into(),
                source: None,
            })
            .collect();
        assert_eq!(store.apply_batch("p1", ops).unwrap().len(), MEMORY_MAX_ENTRIES);

        let overflow = store.apply_batch(
            "p1",
            vec![MemoryOp::Add {
                slug: "item-overflow".into(),
                kind: MemoryKind::Fact,
                line: "Too many".into(),
                body: "x".into(),
                source: None,
            }],
        );
        assert!(overflow.is_err());

        // archive 允许最多 10000 字符，普通 kind 超过 2000 拒绝
        let long_body = "a".repeat(3_000);
        assert!(
            store
                .apply_batch(
                    "p2",
                    vec![MemoryOp::Add {
                        slug: "fact-too-long".into(),
                        kind: MemoryKind::Fact,
                        line: "Too long".into(),
                        body: long_body.clone(),
                        source: None,
                    }]
                )
                .is_err()
        );
        assert!(
            store
                .apply_batch(
                    "p2",
                    vec![MemoryOp::Add {
                        slug: "archive-ok".into(),
                        kind: MemoryKind::Archive,
                        line: "Long archive note".into(),
                        body: long_body,
                        source: None,
                    }]
                )
                .is_ok()
        );
    }

    #[test]
    fn dreaming_candidate_does_not_mutate_main_store_until_applied() {
        let dir = TestDir::new("dream");
        let store = MemoryStore::new(dir.path());

        store
            .apply_batch(
                "proj-1",
                vec![
                    MemoryOp::Add {
                        slug: "keep-me".into(),
                        kind: MemoryKind::Fact,
                        line: "Keep unchanged".into(),
                        body: "Same".into(),
                        source: None,
                    },
                    MemoryOp::Add {
                        slug: "update-me".into(),
                        kind: MemoryKind::Decision,
                        line: "Old decision".into(),
                        body: "Old body".into(),
                        source: None,
                    },
                    MemoryOp::Add {
                        slug: "drop-me".into(),
                        kind: MemoryKind::Lesson,
                        line: "Obsolete lesson".into(),
                        body: "Drop".into(),
                        source: None,
                    },
                ],
            )
            .unwrap();

        let diff = store
            .save_candidate(
                "proj-1",
                vec![
                    MemoryEntry {
                        slug: "keep-me".into(),
                        kind: MemoryKind::Fact,
                        line: "Keep unchanged".into(),
                        body: "Same".into(),
                        source: None,
                        updated: 1_740_000_000,
                    },
                    sample_entry("update-me", MemoryKind::Decision, "New decision", "New body"),
                    sample_entry("brand-new", MemoryKind::Lesson, "Synthesized insight", "Body"),
                ],
                "Merged obsolete entries and refined decision".into(),
                Some("Focus on architecture decisions".into()),
            )
            .unwrap();

        assert!(diff.has_candidate);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.updated.len(), 1);
        assert_eq!(diff.removed.len(), 1);
        assert_eq!(diff.unchanged_count, 1);
        assert_eq!(store.load("proj-1").unwrap().len(), 3);
        assert!(store.load("proj-1").unwrap().iter().any(|e| e.slug == "drop-me"));

        // 应用候选后，主存储原子替换且候选文件被清除
        let applied = store.apply_candidate("proj-1").unwrap();
        assert_eq!(applied.len(), 3);
        assert!(applied.iter().any(|e| e.slug == "brand-new"));
        assert!(!applied.iter().any(|e| e.slug == "drop-me"));
        assert!(!store.has_candidate("proj-1"));
    }

    #[test]
    fn concurrent_apply_batch_preserves_all_entries_under_scope_lock() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-memory-race-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = Arc::new(MemoryStore::new(&dir));
        let mut handles = Vec::new();
        for t in 0..8usize {
            let s = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for i in 0..5usize {
                    s.apply_batch(
                        "proj-race",
                        vec![MemoryOp::Add {
                            slug: format!("entry-{t}-{i}"),
                            kind: MemoryKind::Fact,
                            line: format!("Concurrent fact {t}-{i}"),
                            body: format!("Body {t}-{i}"),
                            source: None,
                        }],
                    )
                    .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let entries = store.load("proj-race").unwrap();
        assert_eq!(entries.len(), 40);
        for t in 0..8usize {
            for i in 0..5usize {
                let slug = format!("entry-{t}-{i}");
                assert!(
                    entries.iter().any(|e| e.slug == slug),
                    "missing concurrently written entry {slug}"
                );
            }
        }
        // summary_map 不把 .<scope>.lock 文件误识别为项目 ID
        let summary = store.summary_map();
        assert_eq!(summary.len(), 1);
        assert!(summary.contains_key("proj-race"));
        let _ = fs::remove_dir_all(&dir);
    }
}
