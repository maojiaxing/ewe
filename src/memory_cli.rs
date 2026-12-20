//! `ewe memory` 本机 CLI：读写项目级结构化 Memory 与 Dreaming 候选整理存储。
//! 不启动宿主实例，直接对 `<state_dir>/memory/` 做原子校验读写。

use anyhow::{Context, Result, bail};
use ewe_core::memory::{
    MEMORY_MAX_ENTRIES, MemoryEntry, MemoryKind, MemoryOp, MemorySource, MemoryStore,
};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn flag_values(args: &[String], flag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag
            && let Some(v) = args.get(i + 1)
        {
            out.push(v.clone());
            i += 2;
            continue;
        }
        i += 1;
    }
    out
}

fn parse_kind(raw: &str) -> Result<MemoryKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "decision" => Ok(MemoryKind::Decision),
        "fact" => Ok(MemoryKind::Fact),
        "lesson" => Ok(MemoryKind::Lesson),
        "archive" => Ok(MemoryKind::Archive),
        other => bail!("无效的 kind: {other}（允许 decision | fact | lesson | archive）"),
    }
}

fn require_scope(args: &[String]) -> Result<String> {
    flag_value(args, "--scope")
        .or_else(|| flag_value(args, "--project"))
        .context("缺少 --scope <global|ewe|project_id>（或兼容参数 --project <id>）")
}

fn read_json_arg(args: &[String], inline_flag: &str, file_flag: &str) -> Result<String> {
    if let Some(raw) = flag_value(args, inline_flag) {
        return Ok(raw);
    }
    if let Some(path) = flag_value(args, file_flag) {
        return fs::read_to_string(&path)
            .with_context(|| format!("读取 JSON 文件失败: {path}"));
    }
    bail!("需要提供 {inline_flag} <json> 或 {file_flag} <path>");
}

pub fn execute(state_dir: &Path, args: &[String]) -> Result<Value> {
    let store = MemoryStore::new(state_dir);
    let sub = args.first().map(String::as_str).unwrap_or("help");

    match sub {
        "index" => {
            let scope = require_scope(args)?;
            let items = store.index(&scope)?;
            Ok(json!({
                "scope": scope,
                "projectId": scope,
                "count": items.len(),
                "limit": MEMORY_MAX_ENTRIES,
                "hasCandidate": store.has_candidate(&scope),
                "items": items,
            }))
        }
        "get" => {
            let scope = require_scope(args)?;
            let slugs = flag_values(args, "--slug");
            let filter = if slugs.is_empty() {
                None
            } else {
                Some(slugs.as_slice())
            };
            let entries = store.get(&scope, filter)?;
            Ok(json!({
                "scope": scope,
                "projectId": scope,
                "count": entries.len(),
                "limit": MEMORY_MAX_ENTRIES,
                "hasCandidate": store.has_candidate(&scope),
                "entries": entries,
            }))
        }
        "add" => {
            let scope = require_scope(args)?;
            let slug = flag_value(args, "--slug").context("缺少 --slug")?;
            let kind = parse_kind(&flag_value(args, "--kind").context("缺少 --kind")?)?;
            let line = flag_value(args, "--line").context("缺少 --line")?;
            let body = flag_value(args, "--body").unwrap_or_default();
            let source = flag_value(args, "--conversation-id").map(|cid| MemorySource {
                conversation_id: cid,
                message_id: flag_value(args, "--message-id"),
                note: flag_value(args, "--note"),
            });
            let entries = store.apply_batch(
                &scope,
                vec![MemoryOp::Add {
                    slug,
                    kind,
                    line,
                    body,
                    source,
                }],
            )?;
            Ok(json!({
                "scope": scope,
                "projectId": scope,
                "count": entries.len(),
                "limit": MEMORY_MAX_ENTRIES,
                "entries": entries,
            }))
        }
        "update" => {
            let scope = require_scope(args)?;
            let slug = flag_value(args, "--slug").context("缺少 --slug")?;
            let kind = flag_value(args, "--kind").map(|k| parse_kind(&k)).transpose()?;
            let line = flag_value(args, "--line");
            let body = flag_value(args, "--body");
            let entries = store.apply_batch(
                &scope,
                vec![MemoryOp::Update {
                    slug,
                    kind,
                    line,
                    body,
                    source: None,
                }],
            )?;
            Ok(json!({
                "scope": scope,
                "projectId": scope,
                "count": entries.len(),
                "limit": MEMORY_MAX_ENTRIES,
                "entries": entries,
            }))
        }
        "delete" => {
            let scope = require_scope(args)?;
            let slug = flag_value(args, "--slug").context("缺少 --slug")?;
            let entries = store.apply_batch(&scope, vec![MemoryOp::Delete { slug }])?;
            Ok(json!({
                "scope": scope,
                "projectId": scope,
                "count": entries.len(),
                "limit": MEMORY_MAX_ENTRIES,
                "entries": entries,
            }))
        }
        "mutate" => {
            let scope = require_scope(args)?;
            let raw = read_json_arg(args, "--ops-json", "--ops-file")?;
            let ops: Vec<MemoryOp> =
                serde_json::from_str(&raw).context("解析 MemoryOp[] JSON 失败")?;
            let entries = store.apply_batch(&scope, ops)?;
            Ok(json!({
                "scope": scope,
                "projectId": scope,
                "count": entries.len(),
                "limit": MEMORY_MAX_ENTRIES,
                "entries": entries,
            }))
        }
        "candidate" => {
            let action = args.get(1).map(String::as_str).unwrap_or("help");
            let scope = require_scope(args)?;
            match action {
                "save" => {
                    let raw = read_json_arg(args, "--entries-json", "--entries-file")?;
                    let entries: Vec<MemoryEntry> =
                        serde_json::from_str(&raw).context("解析 MemoryEntry[] JSON 失败")?;
                    let summary = flag_value(args, "--summary").unwrap_or_default();
                    let instructions = flag_value(args, "--instructions");
                    let diff = store.save_candidate(&scope, entries, summary, instructions)?;
                    Ok(json!(diff))
                }
                "diff" => {
                    let diff = store.diff_candidate(&scope)?;
                    Ok(json!(diff))
                }
                "apply" => {
                    let entries = store.apply_candidate(&scope)?;
                    Ok(json!({
                        "scope": scope,
                        "projectId": scope,
                        "count": entries.len(),
                        "limit": MEMORY_MAX_ENTRIES,
                        "entries": entries,
                    }))
                }
                "discard" => {
                    let discarded = store.discard_candidate(&scope)?;
                    Ok(json!({
                        "scope": scope,
                        "projectId": scope,
                        "discarded": discarded,
                    }))
                }
                _ => bail!(
                    "未知 candidate 子命令: {action}（支持 save | diff | apply | discard）"
                ),
            }
        }
        _ => bail!(
            "用法: ewe memory <index|get|add|update|delete|mutate|candidate <save|diff|apply|discard>> --scope <global|ewe|project_id> [--state-dir <dir>] [--json]"
        ),
    }
}

pub fn run(state_dir: &Path, args: &[String]) -> i32 {
    let as_json = args.iter().any(|a| a == "--json");
    match execute(state_dir, args) {
        Ok(val) => {
            if as_json {
                println!("{val}");
            } else {
                println!("{val:#}");
            }
            0
        }
        Err(err) => {
            if as_json {
                eprintln!("{}", json!({ "error": err.to_string() }));
            } else {
                eprintln!("ewe memory error: {err:#}");
            }
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn cli_end_to_end_crud_and_candidate_flow() {
        let dir = tempfile::tempdir().unwrap();
        let added = execute(
            dir.path(),
            &s(&[
                "add",
                "--project",
                "proj-a",
                "--slug",
                "keep-minimal",
                "--kind",
                "decision",
                "--line",
                "Prefer minimal diffs",
                "--body",
                "Do not add unused abstractions.",
            ]),
        )
        .unwrap();
        assert_eq!(added["count"], 1);

        let idx = execute(dir.path(), &s(&["index", "--project", "proj-a"])).unwrap();
        assert_eq!(idx["items"][0]["slug"], "keep-minimal");

        let got = execute(
            dir.path(),
            &s(&["get", "--project", "proj-a", "--slug", "keep-minimal"]),
        )
        .unwrap();
        assert_eq!(got["entries"][0]["body"], "Do not add unused abstractions.");

        let cand = execute(
            dir.path(),
            &s(&[
                "candidate",
                "save",
                "--project",
                "proj-a",
                "--summary",
                "Distilled",
                "--entries-json",
                r#"[{"slug":"keep-minimal","kind":"decision","line":"Prefer minimal diffs","body":"Updated body."}]"#,
            ]),
        )
        .unwrap();
        assert_eq!(cand["hasCandidate"], true);
        assert_eq!(cand["updated"].as_array().unwrap().len(), 1);

        let applied = execute(
            dir.path(),
            &s(&["candidate", "apply", "--project", "proj-a"]),
        )
        .unwrap();
        assert_eq!(applied["entries"][0]["body"], "Updated body.");

        // 支持 --scope global / --scope ewe 内置作用域
        let g = execute(
            dir.path(),
            &s(&[
                "add",
                "--scope",
                "global",
                "--slug",
                "lang-zh",
                "--kind",
                "fact",
                "--line",
                "Reply in Chinese",
            ]),
        )
        .unwrap();
        assert_eq!(g["scope"], "global");
        assert_eq!(g["count"], 1);
    }
}
