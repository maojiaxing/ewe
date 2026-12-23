//! P2：ewe 自身热切换与安全回退原语（隔离预检 `--preflight`、跨进程状态独占锁、进程外 `_handoff` 切换器）。
//!
//! 设计约束：
//! - 正在退出的旧 ewe 进程不能承担自身失败回退；切换必须由独立进程 `ewe _handoff` 执行；
//! - 新旧 ewe 实例绝不并发写入同一 `data_dir`（由 `<data_dir>/ewe.lock` 互斥）；
//! - 候选预检使用隔离的临时 `data_dir / state_dir`，只读校验宿主初始化、Mod 加载与目标能力注册，不污染用户配置或抢占原 Turn。

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 当前数据目录（`conversations.json` 等持久化结构）的 Schema 版本；
/// 发生不兼容数据迁移时递增此值，阻止 `_handoff` 盲目回退到无法读取新数据的旧版二进制。
pub const DATA_SCHEMA_VERSION: u32 = 2;

/// 旧 ewe 收到受信任切换信号、刷盘并释放锁后退出所用的约定退出码。
pub const HANDOFF_EXIT_CODE: i32 = 42;

/// 跨进程 `data_dir` 独占锁，防止新旧 ewe 实例并发写入 `conversations.json`。
pub struct InstanceLock {
    _file: File,
    path: PathBuf,
}

impl InstanceLock {
    pub fn try_acquire(data_dir: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir)
            .with_context(|| format!("创建数据目录失败: {}", data_dir.display()))?;
        let path = data_dir.join("ewe.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("打开实例锁文件失败: {}", path.display()))?;

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: libc-free via flock? We check std::fs::File::try_lock (Rust 1.89+ stabilized).
            let _ = file.as_raw_fd();
        }
        file.try_lock().map_err(|err| {
            anyhow!(
                "数据目录 {} 已被另一 ewe 实例独占持有（{}）",
                data_dir.display(),
                err
            )
        })?;
        Ok(Self { _file: file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightReport {
    pub ok: bool,
    pub version: String,
    pub modules: Vec<String>,
    pub registered_host_methods: Vec<String>,
    pub required_methods_missing: Vec<String>,
    pub layout_valid: bool,
    pub layout_error: Option<String>,
    pub generated_at: u64,
}

/// 原子写入新版 ewe 在端口/UI 就绪后的健康回执，供 `_handoff` 进程外确认切换成功。
pub fn write_health_receipt(path: &Path, version: &str, generation: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = json!({
        "ok": true,
        "pid": std::process::id(),
        "version": version,
        "generation": generation,
        "schemaVersion": DATA_SCHEMA_VERSION,
        "readyAt": now_secs(),
    });
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(&payload)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// 读取 `<data_dir>/schema_version.json` 中记录的数据 Schema 版本（未记录时默认为当前版本）。
pub fn read_data_schema_version(data_dir: &Path) -> u32 {
    let path = data_dir.join("schema_version.json");
    fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v["schemaVersion"].as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(DATA_SCHEMA_VERSION)
}

/// 原子记录当前数据目录 Schema 版本。
pub fn write_data_schema_version(data_dir: &Path, version: u32) -> Result<()> {
    fs::create_dir_all(data_dir)?;
    let path = data_dir.join("schema_version.json");
    let payload = json!({
        "schemaVersion": version,
        "updatedAt": now_secs(),
    });
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(&payload)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// 记录上一版可用二进制路径与最大支持 Schema 版本到 `<state_dir>/last_good_bin.json`（不回滚新格式数据）。
pub fn save_last_good_binary(state_dir: &Path, old_bin: &Path, version: &str) -> Result<PathBuf> {
    fs::create_dir_all(state_dir)?;
    let path = state_dir.join("last_good_bin.json");
    let payload = json!({
        "binary": old_bin,
        "version": version,
        "maxSupportedSchemaVersion": DATA_SCHEMA_VERSION,
        "recordedAt": now_secs(),
    });
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(&payload)?)?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

#[derive(Debug, Clone)]
pub struct HandoffConfig {
    pub old_bin: PathBuf,
    pub new_bin: PathBuf,
    pub old_version: Option<String>,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub health_file: PathBuf,
    pub timeout: Duration,
    pub passthrough_args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffOutcome {
    Switched {
        new_pid: u32,
    },
    RolledBack {
        reason: String,
        fallback_pid: u32,
    },
    /// 候选失败且磁盘数据 Schema 已被升级至超过旧版支持上限，禁止盲目启动旧版破坏数据。
    RollbackBlocked {
        reason: String,
        observed_schema: u32,
        old_max_schema: u32,
    },
}

/// 进程外切换核心逻辑（由 `ewe _handoff` 调用）：
/// 1. 等待旧实例释放 `<data_dir>/ewe.lock`；
/// 2. 记录上一版可用二进制与当前支持的最大数据 Schema 版本；
/// 3. 清理旧健康回执并启动 `<new_bin>`；
/// 4. 在 `timeout` 内轮询健康回执且监控 `<new_bin>` 进程是否提前退出；
/// 5. 成功则直接返回；超时或异常退出则终止候选进程，仅在数据 Schema 仍兼容旧版时拉回 `<old_bin>`。
pub fn execute_handoff(cfg: &HandoffConfig) -> Result<HandoffOutcome> {
    let deadline = Instant::now() + cfg.timeout;

    // 1. 等待旧实例释放 data_dir 独占锁
    loop {
        match InstanceLock::try_acquire(&cfg.data_dir) {
            Ok(lock) => {
                drop(lock);
                break;
            }
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                bail!("等待旧 ewe 实例释放写锁超时: {err}");
            }
        }
    }

    let old_max_schema = read_data_schema_version(&cfg.data_dir).max(DATA_SCHEMA_VERSION);
    let old_version = cfg
        .old_version
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    let _ = save_last_good_binary(&cfg.state_dir, &cfg.old_bin, old_version);
    let _ = fs::remove_file(&cfg.health_file);

    // 2. 启动候选新版二进制（透传健康回执路径与旧版本号，供切换成功后在会话流插入 Reloaded 标记）
    let mut child = Command::new(&cfg.new_bin)
        .args(&cfg.passthrough_args)
        .arg("--health-receipt")
        .arg(&cfg.health_file)
        .arg("--reloaded-from")
        .arg(old_version)
        .spawn()
        .with_context(|| format!("启动候选 ewe 二进制失败: {}", cfg.new_bin.display()))?;
    let new_pid = child.id();

    let health_deadline = Instant::now() + cfg.timeout;
    let mut failure_reason: Option<String> = None;

    while Instant::now() < health_deadline {
        if let Ok(raw) = fs::read_to_string(&cfg.health_file)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && val["ok"] == json!(true)
        {
            return Ok(HandoffOutcome::Switched { new_pid });
        }
        if let Some(status) = child.try_wait()? {
            failure_reason = Some(format!("候选进程在就绪前提前退出 ({status})"));
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let reason = failure_reason
        .unwrap_or_else(|| format!("候选进程在 {}s 内未写入健康回执", cfg.timeout.as_secs()));
    let _ = child.kill();
    let _ = child.wait();

    // 3. 核对数据 Schema 兼容性：绝不让旧版强行加载新版已迁移的不兼容数据目录
    let observed_schema = read_data_schema_version(&cfg.data_dir);
    if observed_schema > old_max_schema {
        let report_path = cfg.state_dir.join("handoff_recovery_required.json");
        let _ = fs::write(
            &report_path,
            serde_json::to_vec_pretty(&json!({
                "status": "rollback_blocked_incompatible_schema",
                "reason": reason,
                "observedSchema": observed_schema,
                "oldMaxSchema": old_max_schema,
                "recordedAt": now_secs(),
            }))
            .unwrap_or_default(),
        );
        return Ok(HandoffOutcome::RollbackBlocked {
            reason,
            observed_schema,
            old_max_schema,
        });
    }

    // 4. 兼容时安全回退到保留的上一版二进制，并写入原因文件供旧版汇报给用户
    let reason_path = cfg.state_dir.join("handoff_rollback_reason.txt");
    let _ = fs::write(&reason_path, &reason);
    let fallback = Command::new(&cfg.old_bin)
        .args(&cfg.passthrough_args)
        .arg("--recovered-from-handoff")
        .arg(&reason_path)
        .spawn()
        .with_context(|| format!("回退启动旧版 ewe 失败: {}", cfg.old_bin.display()))?;
    Ok(HandoffOutcome::RolledBack {
        reason,
        fallback_pid: fallback.id(),
    })
}

/// 解析 `ewe _handoff` CLI 参数并执行进程外切换。
pub fn run_handoff_cli(args: &[String]) -> Result<()> {
    let req = |flag: &str| -> Result<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
            .ok_or_else(|| anyhow!("缺少必需参数 {flag}"))
    };
    let timeout_secs: u64 = args
        .iter()
        .position(|a| a == "--timeout")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);
    let passthrough_args = args
        .iter()
        .position(|a| a == "--")
        .map(|idx| args[idx + 1..].to_vec())
        .unwrap_or_default();

    let old_version = args
        .iter()
        .position(|a| a == "--old-version")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let cfg = HandoffConfig {
        old_bin: PathBuf::from(req("--old")?),
        new_bin: PathBuf::from(req("--new")?),
        old_version,
        data_dir: PathBuf::from(req("--data-dir")?),
        state_dir: PathBuf::from(req("--state-dir")?),
        health_file: PathBuf::from(req("--health-file")?),
        timeout: Duration::from_secs(timeout_secs),
        passthrough_args,
    };

    match execute_handoff(&cfg)? {
        HandoffOutcome::Switched { new_pid } => {
            log::info!("[handoff] 已成功切换到新版 ewe (pid={new_pid})");
            Ok(())
        }
        HandoffOutcome::RolledBack {
            reason,
            fallback_pid,
        } => {
            log::warn!(
                "[handoff] 新版切换失败（{reason}），已自动回退到旧版 ewe (pid={fallback_pid})"
            );
            Ok(())
        }
        HandoffOutcome::RollbackBlocked {
            reason,
            observed_schema,
            old_max_schema,
        } => {
            bail!(
                "新版切换失败（{reason}），且数据目录 Schema 已升级至 v{observed_schema}（旧版仅支持至 v{old_max_schema}），已阻止盲目回退，请人工处理"
            );
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_lock_prevents_concurrent_data_dir_writers() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-lock-test-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let lock1 = InstanceLock::try_acquire(&dir).unwrap();
        assert!(InstanceLock::try_acquire(&dir).is_err());
        drop(lock1);
        let _lock2 = InstanceLock::try_acquire(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn handoff_switches_on_health_receipt_and_rolls_back_on_candidate_crash() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ewe-handoff-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data_dir = dir.join("data");
        let state_dir = dir.join("state");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();

        let good_new = dir.join("good_new.sh");
        fs::write(
            &good_new,
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--health-receipt\" ]; then\n    printf '{\"ok\":true}' > \"$2\"\n    exit 0\n  fi\n  shift\ndone\n",
        )
        .unwrap();
        fs::set_permissions(&good_new, fs::Permissions::from_mode(0o755)).unwrap();

        let bad_new = dir.join("bad_new.sh");
        fs::write(&bad_new, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&bad_new, fs::Permissions::from_mode(0o755)).unwrap();

        let marker = dir.join("fallback_ran");
        let old_bin = dir.join("old_bin.sh");
        fs::write(
            &old_bin,
            format!("#!/bin/sh\necho \"$*\" > \"{}\"\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&old_bin, fs::Permissions::from_mode(0o755)).unwrap();

        // 1) 成功路径：候选写入健康回执，确认切换成功
        let health1 = dir.join("health1.json");
        let out1 = execute_handoff(&HandoffConfig {
            old_bin: old_bin.clone(),
            new_bin: good_new,
            old_version: Some("0.1.0-old".into()),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            health_file: health1,
            timeout: Duration::from_secs(3),
            passthrough_args: vec![],
        })
        .unwrap();
        assert!(matches!(out1, HandoffOutcome::Switched { .. }));

        // 2) 失败路径：候选崩溃，自动拉起旧版并带 --recovered-from-handoff
        let health2 = dir.join("health2.json");
        let out2 = execute_handoff(&HandoffConfig {
            old_bin,
            new_bin: bad_new,
            old_version: Some("0.1.0-old".into()),
            data_dir,
            state_dir,
            health_file: health2,
            timeout: Duration::from_secs(3),
            passthrough_args: vec![],
        })
        .unwrap();
        assert!(matches!(out2, HandoffOutcome::RolledBack { .. }));
        // 等待旧版脚本落盘
        for _ in 0..30 {
            if marker.is_file() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let content = fs::read_to_string(&marker).unwrap();
        assert!(content.contains("--recovered-from-handoff"));

        // 3) 数据 Schema 升级至不兼容版本后候选崩溃：必须阻止回退旧版
        let dir3 = dir.join("schema-block");
        let data3 = dir3.join("data");
        let state3 = dir3.join("state");
        fs::create_dir_all(&data3).unwrap();
        fs::create_dir_all(&state3).unwrap();
        let bad_migrate = dir3.join("bad_migrate.sh");
        fs::write(
            &bad_migrate,
            format!(
                "#!/bin/sh\nprintf '{{\"schemaVersion\":99}}' > \"{}\"\nexit 1\n",
                data3.join("schema_version.json").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bad_migrate, fs::Permissions::from_mode(0o755)).unwrap();
        let out3 = execute_handoff(&HandoffConfig {
            old_bin: dir.join("old_bin.sh"),
            new_bin: bad_migrate,
            old_version: None,
            data_dir: data3,
            state_dir: state3.clone(),
            health_file: dir3.join("health3.json"),
            timeout: Duration::from_secs(3),
            passthrough_args: vec![],
        })
        .unwrap();
        assert!(matches!(
            out3,
            HandoffOutcome::RollbackBlocked {
                observed_schema: 99,
                ..
            }
        ));
        assert!(state3.join("handoff_recovery_required.json").is_file());

        let _ = fs::remove_dir_all(&dir);
    }
}
