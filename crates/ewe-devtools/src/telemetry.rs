//! T7：DevTools / MCP 工具调用失败轻量留痕，供 `@ewe` 定期审计减熵。
//!
//! - 统一在 `Service::handle` 记录 `dev.*` 调用（覆盖 CLI `ewe dev` 与 MCP `ewe_dev_*`）
//! - 持久化到 `<state_dir>/devtools-telemetry.json`（滚动保留最近 200 条失败样本 + 按 method/errorKind 聚合）
//! - 绝不记录聊天正文、凭据、文件路径或敏感参数

use ewe_core::copy_store::write_atomic;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const TELEMETRY_SCHEMA_VERSION: u32 = 1;
const MAX_RECENT_FAILURES: usize = 200;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodStats {
    pub calls: u64,
    pub failures: u64,
    pub total_duration_ms: u64,
    pub max_duration_ms: u64,
    #[serde(default)]
    pub error_counts: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureSample {
    pub ts: u64,
    pub method: String,
    pub error_kind: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TelemetryFile {
    version: u32,
    total_calls: u64,
    total_failures: u64,
    #[serde(default)]
    by_method: BTreeMap<String, MethodStats>,
    #[serde(default)]
    recent_failures: Vec<FailureSample>,
}

pub struct TelemetryStore {
    path: PathBuf,
    state: Mutex<TelemetryFile>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl TelemetryStore {
    pub fn ephemeral() -> Self {
        Self {
            path: PathBuf::new(),
            state: Mutex::new(TelemetryFile {
                version: TELEMETRY_SCHEMA_VERSION,
                ..Default::default()
            }),
        }
    }

    pub fn load_or_new(state_dir: &Path) -> Self {
        let path = state_dir.join("devtools-telemetry.json");
        let mut file = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<TelemetryFile>(&raw).ok())
            .unwrap_or_default();
        file.version = TELEMETRY_SCHEMA_VERSION;
        Self {
            path,
            state: Mutex::new(file),
        }
    }

    pub fn record(&self, method: &str, ok: bool, error_kind: Option<&str>, duration_ms: u64) {
        if method.is_empty() || matches!(method, "dev.hello" | "dev.telemetry.summary") {
            return;
        }
        let snapshot = {
            let mut guard = self.state.lock().unwrap();
            guard.total_calls = guard.total_calls.saturating_add(1);
            let fail_kind = (!ok).then(|| error_kind.unwrap_or("unknown").to_string());
            {
                let entry = guard.by_method.entry(method.to_string()).or_default();
                entry.calls = entry.calls.saturating_add(1);
                entry.total_duration_ms = entry.total_duration_ms.saturating_add(duration_ms);
                if duration_ms > entry.max_duration_ms {
                    entry.max_duration_ms = duration_ms;
                }
                if let Some(ref kind) = fail_kind {
                    entry.failures = entry.failures.saturating_add(1);
                    *entry.error_counts.entry(kind.clone()).or_insert(0) += 1;
                }
            }
            let should_flush = if let Some(kind) = fail_kind {
                guard.total_failures = guard.total_failures.saturating_add(1);
                guard.recent_failures.push(FailureSample {
                    ts: now_secs(),
                    method: method.to_string(),
                    error_kind: kind,
                    duration_ms,
                });
                if guard.recent_failures.len() > MAX_RECENT_FAILURES {
                    let drop_n = guard.recent_failures.len() - MAX_RECENT_FAILURES;
                    guard.recent_failures.drain(0..drop_n);
                }
                true
            } else {
                guard.total_calls % 20 == 0
            };
            should_flush.then(|| guard.clone())
        };

        if !self.path.as_os_str().is_empty()
            && let Some(data) = snapshot
            && let Ok(bytes) = serde_json::to_vec_pretty(&data)
        {
            if let Some(parent) = self.path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = write_atomic(&self.path, &bytes);
        }
    }

    pub fn summary(&self, limit: usize) -> Value {
        let guard = self.state.lock().unwrap();
        let cap = limit.clamp(1, MAX_RECENT_FAILURES);
        let mut methods: Vec<Value> = guard
            .by_method
            .iter()
            .map(|(method, stats)| {
                let avg_ms = if stats.calls > 0 {
                    stats.total_duration_ms / stats.calls
                } else {
                    0
                };
                json!({
                    "method": method,
                    "calls": stats.calls,
                    "failures": stats.failures,
                    "avgDurationMs": avg_ms,
                    "maxDurationMs": stats.max_duration_ms,
                    "errorCounts": stats.error_counts,
                })
            })
            .collect();
        methods.sort_by(|a, b| {
            let fa = a["failures"].as_u64().unwrap_or(0);
            let fb = b["failures"].as_u64().unwrap_or(0);
            fb.cmp(&fa).then_with(|| {
                let ca = a["calls"].as_u64().unwrap_or(0);
                let cb = b["calls"].as_u64().unwrap_or(0);
                cb.cmp(&ca)
            })
        });
        let recent: Vec<&FailureSample> = guard
            .recent_failures
            .iter()
            .rev()
            .take(cap)
            .collect();
        json!({
            "totalCalls": guard.total_calls,
            "totalFailures": guard.total_failures,
            "methods": methods,
            "recentFailures": recent,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_aggregates_persists_and_caps_recent_failures() {
        let dir = std::env::temp_dir().join(format!("ewe-telemetry-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = TelemetryStore::load_or_new(&dir);
        store.record("dev.build.check", true, None, 120);
        store.record("dev.build.check", false, Some("invalid_params"), 30);
        store.record("dev.ui.interact", false, Some("timeout"), 5000);

        let sum = store.summary(10);
        assert_eq!(sum["totalCalls"], 3);
        assert_eq!(sum["totalFailures"], 2);
        assert_eq!(sum["recentFailures"].as_array().unwrap().len(), 2);
        assert_eq!(sum["recentFailures"][0]["method"], "dev.ui.interact");

        // 重载磁盘文件后统计与失败样本不丢失
        let reloaded = TelemetryStore::load_or_new(&dir);
        let sum2 = reloaded.summary(10);
        assert_eq!(sum2["totalFailures"], 2);
        assert_eq!(sum2["recentFailures"].as_array().unwrap().len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }
}
