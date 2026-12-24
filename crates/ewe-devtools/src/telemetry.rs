//! T7：DevTools / MCP 工具调用失败轻量留痕，供 `@ewe` 定期审计减熵。
//!
//! - 统一在 `Service::handle` 记录已知白名单内的 `dev.*` 调用（覆盖 CLI `ewe dev` 与 MCP `ewe_dev_*`）
//! - 持久化到 `<state_dir>/devtools-telemetry.json`（滚动保留最近 200 条失败样本 + 按 method/errorKind 聚合，后台节流原子落盘）
//! - 绝不记录聊天正文、凭据、文件路径或敏感参数，拒绝未知 method 注入

use crate::{activation, drafts, preview, verify};
use ewe_core::copy_store::write_atomic;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TELEMETRY_SCHEMA_VERSION: u32 = 1;
const MAX_RECENT_FAILURES: usize = 200;
const MAX_ERROR_KINDS_PER_METHOD: usize = 32;
const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(2);

const CORE_TELEMETRY_METHODS: &[&str] = &[
    "dev.pair",
    "dev.auth",
    "dev.unpair",
    "dev.inspect",
    "dev.capabilities",
    "dev.layout.tree",
    "dev.mod.list",
    "dev.mod.inspect",
    "dev.diagnostics.list",
    "dev.events.subscribe",
];

/// 仅统计受控白名单内的已知 DevTools 方法（排除高频探测/自查方法 `dev.hello`、`dev.telemetry.summary`），
/// 防止未认证或异常客户端注入任意字符串打爆内存 `by_method` 表。
pub(crate) fn is_allowed_telemetry_method(method: &str) -> bool {
    CORE_TELEMETRY_METHODS.contains(&method)
        || drafts::METHODS.contains(&method)
        || preview::METHODS.contains(&method)
        || verify::METHODS.contains(&method)
        || activation::METHODS.contains(&method)
}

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

struct FlushShared {
    path: PathBuf,
    interval: Duration,
    state: Arc<Mutex<TelemetryFile>>,
    control: Mutex<FlushControl>,
    cv: Condvar,
}

struct FlushControl {
    dirty: bool,
    generation: u64,
    flushed_generation: u64,
    flush_requested: bool,
    shutdown: bool,
    disk_writes: u64,
}

pub struct TelemetryStore {
    state: Arc<Mutex<TelemetryFile>>,
    flusher: Option<Arc<FlushShared>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn persist_snapshot(path: &Path, snapshot: &TelemetryFile) -> bool {
    let Ok(bytes) = serde_json::to_vec_pretty(snapshot) else {
        return false;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    write_atomic(path, &bytes).is_ok()
}

fn run_flush_worker(shared: Arc<FlushShared>) {
    let mut last_flush: Option<Instant> = None;
    loop {
        let target_gen = {
            let mut ctl = shared.control.lock().unwrap();
            loop {
                if ctl.dirty {
                    if ctl.flush_requested || ctl.shutdown {
                        break Some(ctl.generation);
                    }
                    if let Some(prev) = last_flush {
                        let elapsed = prev.elapsed();
                        if elapsed < shared.interval {
                            let wait_for = shared.interval.saturating_sub(elapsed);
                            let (next_ctl, _) = shared.cv.wait_timeout(ctl, wait_for).unwrap();
                            ctl = next_ctl;
                            continue;
                        }
                    }
                    break Some(ctl.generation);
                }
                if ctl.shutdown {
                    break None;
                }
                if ctl.flush_requested {
                    ctl.flush_requested = false;
                    shared.cv.notify_all();
                }
                ctl = shared.cv.wait(ctl).unwrap();
            }
        };

        let Some(target_gen) = target_gen else {
            break;
        };

        let snapshot = shared.state.lock().unwrap().clone();
        let wrote = persist_snapshot(&shared.path, &snapshot);
        last_flush = Some(Instant::now());

        let mut ctl = shared.control.lock().unwrap();
        if wrote {
            ctl.disk_writes = ctl.disk_writes.saturating_add(1);
        }
        ctl.flushed_generation = ctl.flushed_generation.max(target_gen);
        if ctl.generation <= target_gen {
            ctl.dirty = false;
            ctl.flush_requested = false;
        }
        shared.cv.notify_all();
    }
}

impl TelemetryStore {
    pub fn ephemeral() -> Self {
        Self {
            state: Arc::new(Mutex::new(TelemetryFile {
                version: TELEMETRY_SCHEMA_VERSION,
                ..Default::default()
            })),
            flusher: None,
            worker: Mutex::new(None),
        }
    }

    pub fn load_or_new(state_dir: &Path) -> Self {
        Self::load_or_new_with_interval(state_dir, DEFAULT_FLUSH_INTERVAL)
    }

    fn load_or_new_with_interval(state_dir: &Path, interval: Duration) -> Self {
        let path = state_dir.join("devtools-telemetry.json");
        let mut file = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<TelemetryFile>(&raw).ok())
            .unwrap_or_default();
        file.version = TELEMETRY_SCHEMA_VERSION;
        file.by_method
            .retain(|method, _| is_allowed_telemetry_method(method));
        file.recent_failures
            .retain(|sample| is_allowed_telemetry_method(&sample.method));
        if file.recent_failures.len() > MAX_RECENT_FAILURES {
            let drop_n = file.recent_failures.len() - MAX_RECENT_FAILURES;
            file.recent_failures.drain(0..drop_n);
        }

        let state = Arc::new(Mutex::new(file));
        let shared = Arc::new(FlushShared {
            path,
            interval,
            state: Arc::clone(&state),
            control: Mutex::new(FlushControl {
                dirty: false,
                generation: 0,
                flushed_generation: 0,
                flush_requested: false,
                shutdown: false,
                disk_writes: 0,
            }),
            cv: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("ewe-devtools-telemetry".to_string())
            .spawn(move || run_flush_worker(worker_shared))
            .ok();
        Self {
            state,
            flusher: Some(shared),
            worker: Mutex::new(handle),
        }
    }

    pub fn record(&self, method: &str, ok: bool, error_kind: Option<&str>, duration_ms: u64) {
        if !is_allowed_telemetry_method(method) {
            return;
        }
        {
            let mut guard = self.state.lock().unwrap();
            guard.total_calls = guard.total_calls.saturating_add(1);
            let fail_kind = (!ok).then(|| {
                let raw = error_kind.unwrap_or("unknown").trim();
                if raw.is_empty() || raw.len() > 64 {
                    "other".to_string()
                } else {
                    raw.to_string()
                }
            });
            {
                let entry = guard.by_method.entry(method.to_string()).or_default();
                entry.calls = entry.calls.saturating_add(1);
                entry.total_duration_ms = entry.total_duration_ms.saturating_add(duration_ms);
                if duration_ms > entry.max_duration_ms {
                    entry.max_duration_ms = duration_ms;
                }
                if let Some(ref kind) = fail_kind {
                    entry.failures = entry.failures.saturating_add(1);
                    let bucket = if entry.error_counts.contains_key(kind)
                        || entry.error_counts.len() < MAX_ERROR_KINDS_PER_METHOD
                    {
                        kind.as_str()
                    } else {
                        "other"
                    };
                    *entry.error_counts.entry(bucket.to_string()).or_insert(0) += 1;
                }
            }
            if let Some(kind) = fail_kind {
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
            }
        }

        if let Some(ref shared) = self.flusher {
            let mut ctl = shared.control.lock().unwrap();
            ctl.dirty = true;
            ctl.generation = ctl.generation.saturating_add(1);
            shared.cv.notify_one();
        }
    }

    /// 立即将内存中未落盘的遥测聚合状态异步刷盘并等待当前批次落盘完成。
    pub fn flush(&self) {
        let Some(ref shared) = self.flusher else {
            return;
        };
        let has_worker = self.worker.lock().unwrap().is_some();
        if !has_worker {
            let snapshot = self.state.lock().unwrap().clone();
            let _ = persist_snapshot(&shared.path, &snapshot);
            return;
        }
        let mut ctl = shared.control.lock().unwrap();
        if !ctl.dirty {
            return;
        }
        let target = ctl.generation;
        ctl.flush_requested = true;
        shared.cv.notify_all();
        while ctl.flushed_generation < target && !ctl.shutdown {
            ctl = shared.cv.wait(ctl).unwrap();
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

impl Drop for TelemetryStore {
    fn drop(&mut self) {
        if let Some(ref shared) = self.flusher {
            let mut ctl = shared.control.lock().unwrap();
            ctl.shutdown = true;
            if ctl.dirty {
                ctl.flush_requested = true;
            }
            shared.cv.notify_all();
        }
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_aggregates_persists_and_caps_recent_failures() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-telemetry-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = TelemetryStore::load_or_new(&dir);
        store.record("dev.build.check", true, None, 120);
        store.record("dev.build.check", false, Some("invalid_params"), 30);
        store.record("dev.ui.interact", false, Some("timeout"), 5000);
        store.flush();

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

    #[test]
    fn ignores_unknown_methods_and_throttles_burst_disk_writes() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-telemetry-throttle-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let store = TelemetryStore::load_or_new_with_interval(&dir, Duration::from_secs(30));

        // 1. 注入大量随机未知 method 与高频内部方法：全部忽略，绝不污染 by_method 或触发落盘
        for i in 0..500 {
            store.record(&format!("dev.evil.probe.{i}"), false, Some("denied"), 1);
        }
        store.record("dev.hello", true, None, 1);
        store.record("dev.telemetry.summary", true, None, 1);
        let sum_empty = store.summary(10);
        assert_eq!(sum_empty["totalCalls"], 0);
        assert_eq!(sum_empty["methods"].as_array().unwrap().len(), 0);
        assert!(!dir.join("devtools-telemetry.json").exists());

        // 2. 突发 100 次合法失败调用：后台异步节流合并，绝不每次失败都同步重写磁盘
        for _ in 0..100 {
            store.record("dev.inspect", false, Some("denied"), 5);
        }
        std::thread::sleep(Duration::from_millis(80));
        let writes_during_burst = store
            .flusher
            .as_ref()
            .unwrap()
            .control
            .lock()
            .unwrap()
            .disk_writes;
        assert!(
            writes_during_burst <= 2,
            "100 burst failures must be throttled into <= 2 disk writes, got {writes_during_burst}"
        );

        // 3. 显式 flush / Drop 后完整落盘全部 100 次聚合结果
        drop(store);
        let reloaded = TelemetryStore::load_or_new(&dir);
        let sum = reloaded.summary(10);
        assert_eq!(sum["totalCalls"], 100);
        assert_eq!(sum["totalFailures"], 100);
        assert_eq!(sum["methods"].as_array().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
