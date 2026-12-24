//! P2：ewe 自身热切换与安全回退原语（隔离预检 `--preflight`、跨进程状态独占锁、进程外 `_handoff` 切换器）。
//!
//! 设计约束：
//! - 正在退出的旧 ewe 进程不能承担自身失败回退；切换必须由独立进程 `ewe _handoff` 执行；
//! - 新旧 ewe 实例绝不并发写入同一 `data_dir`（由 `<data_dir>/ewe.lock` 互斥）；
//! - 候选预检使用隔离的临时 `data_dir / state_dir`，只读校验宿主初始化、Mod 加载与目标能力注册，不污染用户配置或抢占原 Turn。

use anyhow::{Context, Result, anyhow, bail};
use ewe_core::copy_store::write_atomic;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 当前数据目录（`conversations.json` 等持久化结构）的 Schema 版本；
/// 发生不兼容数据迁移时递增此值，阻止 `_handoff` 盲目回退到无法读取新数据的旧版二进制。
pub const DATA_SCHEMA_VERSION: u32 = 2;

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
    let payload = json!({
        "ok": true,
        "pid": std::process::id(),
        "version": version,
        "generation": generation,
        "schemaVersion": DATA_SCHEMA_VERSION,
        "readyAt": now_secs(),
    });
    write_atomic(path, &serde_json::to_vec_pretty(&payload)?)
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
    let path = data_dir.join("schema_version.json");
    let payload = json!({
        "schemaVersion": version,
        "updatedAt": now_secs(),
    });
    write_atomic(&path, &serde_json::to_vec_pretty(&payload)?)
}

/// 记录上一版可用二进制路径与显式指定（或自磁盘观测）的最大支持 Schema 版本。
pub fn save_last_good_binary_with_schema(
    state_dir: &Path,
    old_bin: &Path,
    version: &str,
    max_supported_schema: u32,
) -> Result<PathBuf> {
    let path = state_dir.join("last_good_bin.json");
    let payload = json!({
        "binary": old_bin,
        "version": version,
        "maxSupportedSchemaVersion": max_supported_schema,
        "recordedAt": now_secs(),
    });
    write_atomic(&path, &serde_json::to_vec_pretty(&payload)?)?;
    Ok(path)
}

const INTERNAL_HANDOFF_VALUE_FLAGS: &[&str] = &[
    "--health-receipt",
    "--reloaded-from",
    "--recovered-from-handoff",
];

/// 过滤掉 `passthrough_args` 中上一轮 `_handoff` 注入的内部参数（兼容 `--flag val` 与 `--flag=val`），
/// 防止连续热切换时旧参数遮蔽新一轮的 `--health-receipt` / `--reloaded-from` / `--recovered-from-handoff`。
pub fn strip_internal_handoff_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if INTERNAL_HANDOFF_VALUE_FLAGS.contains(&arg.as_str()) {
            i += 2;
            continue;
        }
        if INTERNAL_HANDOFF_VALUE_FLAGS
            .iter()
            .any(|flag| arg.strip_prefix(flag).is_some_and(|rest| rest.starts_with('=')))
        {
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    out
}

#[derive(Debug, Clone)]
pub struct HandoffConfig {
    pub old_bin: PathBuf,
    pub new_bin: PathBuf,
    pub old_version: Option<String>,
    /// 旧版二进制支持的最大数据 Schema 版本；未显式传入时从 `<data_dir>/schema_version.json` 读取，
    /// 绝不与当前执行 `_handoff` 进程的 `DATA_SCHEMA_VERSION` 取 max。
    pub old_max_schema: Option<u32>,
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

    let old_max_schema = cfg
        .old_max_schema
        .unwrap_or_else(|| read_data_schema_version(&cfg.data_dir));
    let old_version = cfg
        .old_version
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    let _ = save_last_good_binary_with_schema(&cfg.state_dir, &cfg.old_bin, old_version, old_max_schema);
    let _ = fs::remove_file(&cfg.health_file);

    let clean_passthrough = strip_internal_handoff_args(&cfg.passthrough_args);

    // 2. 启动候选新版二进制（过滤旧内部切换参数后，再追加本轮健康回执路径与旧版本号）
    let mut child = Command::new(&cfg.new_bin)
        .args(&clean_passthrough)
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
            && val["pid"].as_u64() == Some(u64::from(new_pid))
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
        .args(&clean_passthrough)
        .arg("--recovered-from-handoff")
        .arg(&reason_path)
        .spawn()
        .with_context(|| format!("回退启动旧版 ewe 失败: {}", cfg.old_bin.display()))?;
    Ok(HandoffOutcome::RolledBack {
        reason,
        fallback_pid: fallback.id(),
    })
}

fn handoff_flag_value(handoff_args: &[String], flag: &str) -> Option<String> {
    let mut last = None;
    let mut i = 0;
    while i < handoff_args.len() {
        let arg = &handoff_args[i];
        if arg == flag {
            if let Some(val) = handoff_args.get(i + 1) {
                last = Some(val.clone());
                i += 2;
                continue;
            }
        } else if let Some(val) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            last = Some(val.to_string());
        }
        i += 1;
    }
    last
}

/// 解析 `ewe _handoff` CLI 参数（仅解析 `--` 之前的自有参数，并清理透传参数中的旧内部切换标志）。
pub fn parse_handoff_args(args: &[String]) -> Result<HandoffConfig> {
    let (handoff_args, raw_passthrough) = match args.iter().position(|a| a == "--") {
        Some(idx) => (&args[..idx], &args[idx + 1..]),
        None => (args, &[][..]),
    };

    let req = |flag: &str| -> Result<String> {
        handoff_flag_value(handoff_args, flag).ok_or_else(|| anyhow!("缺少必需参数 {flag}"))
    };
    let timeout_secs: u64 = match handoff_flag_value(handoff_args, "--timeout") {
        Some(raw) => raw
            .parse()
            .with_context(|| format!("非法 --timeout 参数值: {raw}"))?,
        None => 15,
    };
    let old_max_schema: Option<u32> = match handoff_flag_value(handoff_args, "--old-max-schema") {
        Some(raw) => Some(
            raw.parse()
                .with_context(|| format!("非法 --old-max-schema 参数值: {raw}"))?,
        ),
        None => None,
    };
    let old_version = handoff_flag_value(handoff_args, "--old-version");
    let passthrough_args = strip_internal_handoff_args(raw_passthrough);

    Ok(HandoffConfig {
        old_bin: PathBuf::from(req("--old")?),
        new_bin: PathBuf::from(req("--new")?),
        old_version,
        old_max_schema,
        data_dir: PathBuf::from(req("--data-dir")?),
        state_dir: PathBuf::from(req("--state-dir")?),
        health_file: PathBuf::from(req("--health-file")?),
        timeout: Duration::from_secs(timeout_secs),
        passthrough_args,
    })
}

/// 解析 `ewe _handoff` CLI 参数并执行进程外切换。
pub fn run_handoff_cli(args: &[String]) -> Result<()> {
    let cfg = parse_handoff_args(args)?;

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
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--health-receipt\" ]; then\n    printf '{\"ok\":true,\"pid\":%s}' \"$$\" > \"$2\"\n    exit 0\n  fi\n  shift\ndone\n",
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

        // 1) 成功路径：候选写入带匹配 pid 的健康回执，确认切换成功
        let health1 = dir.join("health1.json");
        let out1 = execute_handoff(&HandoffConfig {
            old_bin: old_bin.clone(),
            new_bin: good_new,
            old_version: Some("0.1.0-old".into()),
            old_max_schema: None,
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
            old_max_schema: None,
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
            old_max_schema: None,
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

    #[test]
    fn parse_handoff_args_stops_at_separator_and_strips_internal_passthrough_flags() {
        let args: Vec<String> = [
            "--old",
            "/bin/ewe-old",
            "--new",
            "/bin/ewe-new",
            "--old-version",
            "0.1.0",
            "--old-max-schema",
            "1",
            "--data-dir",
            "/var/data",
            "--state-dir",
            "/var/state",
            "--health-file",
            "/tmp/new-health.json",
            "--",
            "web",
            "--addr",
            "127.0.0.1:8080",
            "--timeout",
            "999",
            "--old-max-schema",
            "99",
            "--data-dir",
            "/user/data",
            "--health-receipt",
            "/tmp/stale-health.json",
            "--reloaded-from=0.0.9",
            "--recovered-from-handoff",
            "/tmp/stale-reason.txt",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let cfg = parse_handoff_args(&args).unwrap();
        assert_eq!(cfg.old_bin, PathBuf::from("/bin/ewe-old"));
        assert_eq!(cfg.new_bin, PathBuf::from("/bin/ewe-new"));
        assert_eq!(cfg.old_version.as_deref(), Some("0.1.0"));
        assert_eq!(cfg.old_max_schema, Some(1));
        assert_eq!(cfg.data_dir, PathBuf::from("/var/data"));
        // -- 之后的 --timeout 不得被 _handoff 误解析
        assert_eq!(cfg.timeout, Duration::from_secs(15));
        assert_eq!(
            cfg.passthrough_args,
            vec![
                "web",
                "--addr",
                "127.0.0.1:8080",
                "--timeout",
                "999",
                "--old-max-schema",
                "99",
                "--data-dir",
                "/user/data",
            ]
        );

        // 缺少 -- 之前的必需参数时，绝不能跨过 -- 误拾取透传参数
        let missing_before_sep: Vec<String> = [
            "--old",
            "/bin/old",
            "--new",
            "/bin/new",
            "--state-dir",
            "/var/state",
            "--health-file",
            "/tmp/h.json",
            "--",
            "--data-dir",
            "/should-not-match",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(parse_handoff_args(&missing_before_sep).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn handoff_blocks_rollback_when_old_schema_is_below_current_data_schema_version() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ewe-handoff-old-schema-{}-{}",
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

        // 模拟旧版数据目录为 v1，而当前执行 _handoff 的新版二进制 DATA_SCHEMA_VERSION == 2
        let old_schema = DATA_SCHEMA_VERSION - 1;
        write_data_schema_version(&data_dir, old_schema).unwrap();

        let migrating_crash = dir.join("migrating_crash.sh");
        fs::write(
            &migrating_crash,
            format!(
                "#!/bin/sh\nprintf '{{\"schemaVersion\":{}}}' > \"{}\"\nexit 1\n",
                DATA_SCHEMA_VERSION,
                data_dir.join("schema_version.json").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&migrating_crash, fs::Permissions::from_mode(0o755)).unwrap();

        let out = execute_handoff(&HandoffConfig {
            old_bin: dir.join("unused_old.sh"),
            new_bin: migrating_crash,
            old_version: Some("0.1.0-v1".into()),
            old_max_schema: None,
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            health_file: dir.join("health.json"),
            timeout: Duration::from_secs(3),
            passthrough_args: vec![],
        })
        .unwrap();
        assert_eq!(
            out,
            HandoffOutcome::RollbackBlocked {
                reason: match &out {
                    HandoffOutcome::RollbackBlocked { reason, .. } => reason.clone(),
                    _ => String::new(),
                },
                observed_schema: DATA_SCHEMA_VERSION,
                old_max_schema: old_schema,
            }
        );

        let last_good: Value = serde_json::from_str(
            &fs::read_to_string(state_dir.join("last_good_bin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            last_good["maxSupportedSchemaVersion"].as_u64(),
            Some(u64::from(old_schema))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn handoff_rejects_wrong_pid_receipt_and_strips_stale_internal_flags() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ewe-handoff-pid-args-{}-{}",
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

        let old_bin = dir.join("old_bin.sh");
        fs::write(&old_bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&old_bin, fs::Permissions::from_mode(0o755)).unwrap();

        // 1) 回执中的 pid 与 new_pid 不匹配时绝不能误判为切换成功
        let wrong_pid_new = dir.join("wrong_pid.sh");
        fs::write(
            &wrong_pid_new,
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--health-receipt\" ]; then\n    printf '{\"ok\":true,\"pid\":999999}' > \"$2\"\n    exit 1\n  fi\n  shift\ndone\n",
        )
        .unwrap();
        fs::set_permissions(&wrong_pid_new, fs::Permissions::from_mode(0o755)).unwrap();

        let out_wrong = execute_handoff(&HandoffConfig {
            old_bin: old_bin.clone(),
            new_bin: wrong_pid_new,
            old_version: Some("0.1.0".into()),
            old_max_schema: Some(DATA_SCHEMA_VERSION),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            health_file: dir.join("health_wrong_pid.json"),
            timeout: Duration::from_secs(3),
            passthrough_args: vec![],
        })
        .unwrap();
        assert!(matches!(out_wrong, HandoffOutcome::RolledBack { .. }));

        // 2) 连续切换透传旧 --health-receipt / --reloaded-from 时必须被过滤，不遮蔽本轮新参数
        let seen_args_path = dir.join("seen_args.txt");
        let recording_new = dir.join("recording_new.sh");
        fs::write(
            &recording_new,
            format!(
                "#!/bin/sh\necho \"$*\" > \"{}\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--health-receipt\" ]; then\n    printf '{{\"ok\":true,\"pid\":%s}}' \"$$\" > \"$2\"\n    exit 0\n  fi\n  shift\ndone\n",
                seen_args_path.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&recording_new, fs::Permissions::from_mode(0o755)).unwrap();

        let new_health = dir.join("health_round2.json");
        let out_clean = execute_handoff(&HandoffConfig {
            old_bin,
            new_bin: recording_new,
            old_version: Some("0.2.0".into()),
            old_max_schema: Some(DATA_SCHEMA_VERSION),
            data_dir,
            state_dir,
            health_file: new_health.clone(),
            timeout: Duration::from_secs(3),
            passthrough_args: vec![
                "web".into(),
                "--health-receipt".into(),
                dir.join("health_round1.json").display().to_string(),
                "--reloaded-from".into(),
                "0.1.0".into(),
                "--recovered-from-handoff=/tmp/old_reason.txt".into(),
                "--addr".into(),
                "127.0.0.1:8080".into(),
            ],
        })
        .unwrap();
        assert!(matches!(out_clean, HandoffOutcome::Switched { .. }));

        let seen = fs::read_to_string(&seen_args_path).unwrap();
        assert!(!seen.contains("health_round1.json"), "stale receipt leaked: {seen}");
        assert!(!seen.contains("0.1.0"), "stale reloaded-from leaked: {seen}");
        assert!(!seen.contains("old_reason.txt"), "stale recovered flag leaked: {seen}");
        assert!(seen.contains(&new_health.display().to_string()));
        assert!(seen.contains("--reloaded-from 0.2.0"));
        assert!(seen.contains("--addr 127.0.0.1:8080"));

        let _ = fs::remove_dir_all(&dir);
    }
}
