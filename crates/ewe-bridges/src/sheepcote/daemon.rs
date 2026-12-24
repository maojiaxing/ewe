//! 嵌入式独立进程 Worker / Holder 运行器（Mode B `EmbeddedSupervisor` + detached `_run-worker` / `_run-holder`）。
//!
//! 对齐 `sheepcote` 隐藏子命令与 `sheepcote-supervisor` 命名约定：
//! - `_run-worker`：使用 `WorkerDaemonOptions::for_runtime_dir`（`managed = true`）并挂载 `EmbeddedHolderEnsurer`
//! - `_run-holder`：使用 `HolderDaemonOptions::for_runtime_dir`（`managed = true`）

use anyhow::{Context, Result, anyhow, bail};
use sheepcote_core::config::{AgentProfileConfig, WorkerConfig};
use sheepcote_runtime::harness::acp::presets::{discover_acp_profiles, gui_extra_search_dirs};
use sheepcote_runtime::{
    EmbeddedHolderEnsurer, HolderDaemonOptions, HolderEnsurer, WorkerDaemonOptions,
    register_sheepcote_holder_on_embedded, run_holder_daemon_with_options,
    run_worker_daemon_with_options,
};
pub use sheepcote_supervisor::embedded::ConnectionMode;
use sheepcote_supervisor::embedded::{EmbeddedSupervisor, EmbeddedSupervisorConfig};
use sheepcote_supervisor::layout::{AppIdentity, AppLayout};
use sheepcote_supervisor::process::{
    LiveProcess, ServiceRuntimeRecord, is_service_lock_held, stop_verified_process_os,
    verify_record_matches_os,
};
use sheepcote_supervisor::service::{ServiceLifecycle, ServiceSpec};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// 嵌入式 Worker 默认放行的会话级动态 MCP 名称（对应上游 R6 `allowed_session_mcp_names`）。
const EMBEDDED_SESSION_MCP_NAMES: &[&str] = &["ewe-devtools", "ewe-orchestrator"];

pub fn parse_connection_mode(raw: &str) -> Result<ConnectionMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(ConnectionMode::Auto),
        "managed" => Ok(ConnectionMode::Managed),
        "embedded" => Ok(ConnectionMode::Embedded),
        other => bail!("不支持的 connection_mode `{other}`，可选值：auto | managed | embedded"),
    }
}

pub fn connection_mode_from_env() -> Result<ConnectionMode> {
    match std::env::var("EWE_CONNECTION_MODE") {
        Ok(raw) if !raw.trim().is_empty() => parse_connection_mode(&raw),
        _ => Ok(ConnectionMode::Auto),
    }
}

/// 解析嵌入式独立进程的 `runtime_dir`：
/// - Unix 优先 `$XDG_RUNTIME_DIR/ewe`（与 devtools 共用目录但文件名不冲突），否则回退 `<state_dir>/run`
/// - Windows 使用 `<state_dir>/run`
pub fn resolve_embedded_runtime_dir(state_dir: &Path) -> PathBuf {
    #[cfg(unix)]
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(xdg);
        if p.is_absolute() && p.is_dir() {
            return p.join("ewe");
        }
    }
    state_dir.join("run")
}

/// 构造 `ewe` 的 `EmbeddedSupervisor` 并注册 detached `_run-worker` 为按需助手。
pub async fn build_and_register_embedded_worker(
    config_dir: &Path,
    worker_state_dir: &Path,
    runtime_dir: PathBuf,
    exe: &Path,
    version: &str,
) -> Result<Arc<EmbeddedSupervisor>> {
    ensure_private_dir(&runtime_dir)?;
    let config_file = config_dir.join("worker.toml");
    let layout = AppLayout::for_embedded(
        AppIdentity::new("ewe", "Ewe"),
        worker_state_dir.to_path_buf(),
        runtime_dir,
        config_file.clone(),
    );
    let embedded = Arc::new(EmbeddedSupervisor::new(EmbeddedSupervisorConfig::new(
        layout, version,
    )));

    let mut spec = ServiceSpec::new("worker", "process")?;
    spec.lifecycle = ServiceLifecycle::OnDemand {
        idle_timeout_ms: None,
    };
    spec.command.program = exe.to_string_lossy().into_owned();
    spec.command.args = vec![
        "_run-worker".to_string(),
        "--runtime-dir".to_string(),
        "${runtime_dir}".to_string(),
        "--state-dir".to_string(),
        worker_state_dir.to_string_lossy().into_owned(),
        "--config".to_string(),
        config_file.to_string_lossy().into_owned(),
        "--generation".to_string(),
        "${generation}".to_string(),
        "--version".to_string(),
        "${version}".to_string(),
    ];
    embedded
        .register_on_demand(spec, Some("worker.sock".to_string()))
        .await?;
    Ok(embedded)
}

/// 只读检查 `runtime_dir` 下是否已有存活且受管的嵌入式 Worker（不会拉起新进程）。
pub fn inspect_embedded_worker(runtime_dir: &Path) -> Result<String> {
    if !is_service_lock_held(runtime_dir, "worker") {
        bail!("本机嵌入式 Worker 未运行");
    }
    let rec = ServiceRuntimeRecord::read_from(runtime_dir, "worker")?
        .context("检测到 worker.lock 但缺少 worker.json")?;
    if !rec.managed {
        bail!("检测到非受管 Worker 进程 (pid={})", rec.pid);
    }
    if !verify_record_matches_os(&rec) {
        bail!("worker.json 与当前 OS 进程身份不匹配 (pid={})", rec.pid);
    }
    Ok(rec.generation)
}

/// 优雅停止 `runtime_dir` 下通过 OS 身份校验的嵌入式受管进程（如 `"worker"` / `"holder"`）。
///
/// 仅在用户显式确认停机或更新换代时调用；`ewe` 正常退出不会调用此函数。
pub async fn stop_embedded_service(
    runtime_dir: &Path,
    service_name: &str,
    grace: Duration,
) -> Result<bool> {
    let Some(rec) = ServiceRuntimeRecord::read_from(runtime_dir, service_name)? else {
        return Ok(false);
    };
    if !rec.managed {
        bail!("拒绝停止非受管进程 `{service_name}` (pid={})", rec.pid);
    }
    let mut live = LiveProcess {
        pid: rec.pid,
        generation: rec.generation.clone(),
        version: rec.version.clone(),
        record: rec,
        child: None,
        control_token: None,
        slot: None,
    };
    stop_verified_process_os(runtime_dir, service_name, &mut live, grace, true).await?;
    Ok(true)
}

/// `ewe _run-worker` 入口：以独立 detached 进程运行 `WorkerRuntime`，并按需通过 `EmbeddedHolderEnsurer` 拉起 `ewe _run-holder`。
pub async fn run_embedded_worker_cli(
    args: &[String],
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let runtime_dir = PathBuf::from(req_arg(args, "--runtime-dir")?);
    let state_dir = opt_arg(args, "--state-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| runtime_dir.join("worker-state"));
    let config_path = opt_arg(args, "--config").map(PathBuf::from);
    let generation =
        opt_arg(args, "--generation").unwrap_or_else(|| format!("worker-{}", ulid::Ulid::new()));
    let version =
        opt_arg(args, "--version").unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let supervisor_pid = opt_arg(args, "--supervisor-pid")
        .map(|s| s.parse::<u32>().context("解析 --supervisor-pid 失败"))
        .transpose()?;
    let supervisor_generation = opt_arg(args, "--supervisor-generation");
    let extra_roots: Vec<PathBuf> = multi_arg(args, "--allowed-root")
        .into_iter()
        .map(PathBuf::from)
        .collect();

    ensure_private_dir(&runtime_dir)?;
    let mut config = load_embedded_worker_config(config_path.as_deref(), &state_dir, &extra_roots)?;
    populate_embedded_agent_profiles(&mut config).await;
    let machine_id = match opt_arg(args, "--machine-id").filter(|s| !s.trim().is_empty()) {
        Some(id) => id,
        None => load_or_create_machine_id(&config.state_dir)?,
    };

    let exe = std::env::current_exe().context("获取当前 ewe 可执行路径失败")?;
    let holder_layout = AppLayout::for_embedded(
        AppIdentity::new("ewe", "Ewe"),
        config.state_dir.clone(),
        runtime_dir.clone(),
        config_path.unwrap_or_else(|| config.state_dir.join("worker.toml")),
    );
    let holder_supervisor = Arc::new(EmbeddedSupervisor::new(EmbeddedSupervisorConfig::new(
        holder_layout,
        &version,
    )));
    register_sheepcote_holder_on_embedded(&holder_supervisor, &exe, None, None).await?;
    let holder_ensurer: Arc<dyn HolderEnsurer> =
        Arc::new(EmbeddedHolderEnsurer::new(holder_supervisor));

    // 使用 for_runtime_dir 保持 managed = true，使 ProcessDriver::adopt 与 attach_worker 均能校验接管。
    let mut opts = WorkerDaemonOptions::for_runtime_dir(machine_id, config, runtime_dir);
    opts.generation = generation;
    opts.version = version;
    opts.supervisor_pid = supervisor_pid;
    opts.supervisor_generation = supervisor_generation;
    opts.holder_ensurer = Some(holder_ensurer);
    opts.remote_dialer = None;

    run_worker_daemon_with_options(opts, shutdown).await
}

/// `ewe _run-holder` 入口：以独立 detached 进程运行 PTY Holder（`managed = true`）。
pub async fn run_embedded_holder_cli(
    args: &[String],
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let runtime_dir = PathBuf::from(req_arg(args, "--runtime-dir")?);
    ensure_private_dir(&runtime_dir)?;

    let mut opts = HolderDaemonOptions::for_runtime_dir(runtime_dir);
    if let Some(generation) = opt_arg(args, "--generation") {
        opts.generation = generation;
    }
    if let Some(ver) = opt_arg(args, "--version") {
        opts.version = ver;
    }
    if let Some(ring) = opt_arg(args, "--ring-bytes") {
        opts.ring_capacity = ring.parse().context("解析 --ring-bytes 失败")?;
    }
    if let Some(idle_ms) = opt_arg(args, "--idle-timeout-ms") {
        opts.idle_timeout =
            Duration::from_millis(idle_ms.parse().context("解析 --idle-timeout-ms 失败")?);
    }
    if let Some(pid) = opt_arg(args, "--supervisor-pid") {
        opts.supervisor_pid = Some(pid.parse().context("解析 --supervisor-pid 失败")?);
    }
    opts.supervisor_generation = opt_arg(args, "--supervisor-generation");

    run_holder_daemon_with_options(opts, shutdown).await
}

fn load_embedded_worker_config(
    config_path: Option<&Path>,
    default_state_dir: &Path,
    extra_roots: &[PathBuf],
) -> Result<WorkerConfig> {
    let mut explicit_state_dir = false;
    let mut cfg = match config_path.filter(|p| p.exists()) {
        Some(path) => {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("读取 Worker 配置失败: {}", path.display()))?;
            let val: toml::Value = toml::from_str(&raw)
                .with_context(|| format!("解析 Worker 配置失败: {}", path.display()))?;
            // 兼容顶层直接写 WorkerConfig 字段，或按 sheepcote.toml 格式写在 [worker] 节下。
            let section = val.get("worker").unwrap_or(&val);
            explicit_state_dir = section
                .as_table()
                .is_some_and(|t| t.contains_key("state_dir"));
            section
                .clone()
                .try_into::<WorkerConfig>()
                .with_context(|| format!("反序列化 WorkerConfig 失败: {}", path.display()))?
        }
        None => WorkerConfig::default(),
    };

    if !explicit_state_dir {
        cfg.state_dir = default_state_dir.to_path_buf();
    }
    if cfg.allowed_exec_prefixes.is_empty() {
        cfg.allowed_exec_prefixes = default_shell_exec_prefixes();
        // 精确放行当前 ewe 自身二进制的 `dev mcp` 与 `orchestrator mcp` 子命令（满足上游 R6 Stdio MCP 校验）
        if let Ok(exe) = std::env::current_exe() {
            let exe_str = exe.to_string_lossy().into_owned();
            cfg.allowed_exec_prefixes.push(vec![
                exe_str.clone(),
                "dev".to_string(),
                "mcp".to_string(),
            ]);
            cfg.allowed_exec_prefixes.push(vec![
                exe_str,
                "orchestrator".to_string(),
                "mcp".to_string(),
            ]);
        }
    }
    if cfg.machine_allowed_roots.is_empty() {
        if !extra_roots.is_empty() {
            cfg.machine_allowed_roots = extra_roots.to_vec();
        } else if let Ok(cwd) = std::env::current_dir() {
            cfg.machine_allowed_roots.push(cwd);
        }
    }
    Ok(cfg)
}

/// 为嵌入式 Worker 的 Agent Profile 补齐 `ewe-devtools` / `ewe-orchestrator` 动态 MCP 名称白名单，
/// 避免自动发现生成的空 `allowed_session_mcp_names` 被上游 Sheepcote R6 校验拒绝。
fn ensure_embedded_session_mcp_allowlist(profile: &mut AgentProfileConfig) {
    for &name in EMBEDDED_SESSION_MCP_NAMES {
        let already = profile.mcp_refs.iter().any(|r| r == name)
            || profile.allowed_session_mcp_names.iter().any(|r| r == name);
        if !already {
            profile.allowed_session_mcp_names.push(name.to_string());
        }
    }
}

/// 将 `discover_acp_profiles` 产出的 `AgentProfileConfig` 规范化为可通过 `WorkerConfig::validate()`
/// 且放行 `ewe-devtools` / `ewe-orchestrator` 的配置。
///
/// 上游 `sheepcote-core` `AgentProfileConfig::validate` 目前的已知 `preset` 白名单不含
/// `"claude"` / `"codex"`，但自动发现已解析出绝对 `binary` 与 `args`，将未知 preset 归一为
/// `"acp"` 既保留全部启动参数又保证 `validate()` 通过。
fn normalize_discovered_profile_for_config(mut cfg: AgentProfileConfig) -> AgentProfileConfig {
    ensure_embedded_session_mcp_allowlist(&mut cfg);
    if cfg.kind == "acp" {
        let valid_preset = matches!(
            cfg.preset.as_deref(),
            None | Some("pi" | "acp" | "gemini" | "opencode" | "cursor" | "kiro")
        );
        if !valid_preset && cfg.binary.as_deref().is_some_and(|b| !b.trim().is_empty()) {
            cfg.preset = Some("acp".to_string());
        }
    }
    cfg
}

/// 预注册本机已安装的 ACP Agent 到嵌入式 `WorkerConfig.agent_profiles`，确保 `ewe-devtools`
/// 与 `ewe-orchestrator` 会话级动态 MCP 通过上游 Sheepcote R6 校验。
async fn populate_embedded_agent_profiles(cfg: &mut WorkerConfig) {
    for profile in cfg.agent_profiles.values_mut() {
        ensure_embedded_session_mcp_allowlist(profile);
    }
    let configured_ids: HashSet<String> = cfg.agent_profiles.keys().cloned().collect();
    let extra_dirs = gui_extra_search_dirs();
    let discovered = discover_acp_profiles(&configured_ids, None, &extra_dirs).await;
    for (id, profile_cfg, _) in discovered {
        let normalized = normalize_discovered_profile_for_config(profile_cfg);
        if let Err(err) = normalized.validate(&id) {
            log::warn!("[worker] 跳过校验失败的预注册 ACP profile `{id}`: {err}");
            continue;
        }
        cfg.agent_profiles.insert(id, normalized);
    }
}

fn default_shell_exec_prefixes() -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut push = |item: String| {
        if !item.is_empty() && !out.iter().any(|p| p.len() == 1 && p[0] == item) {
            out.push(vec![item]);
        }
    };

    #[cfg(unix)]
    {
        if let Ok(shell) = std::env::var("SHELL") {
            let trimmed = shell.trim();
            if !trimmed.is_empty() {
                push(trimmed.to_string());
                if let Some(name) = Path::new(trimmed).file_name().and_then(|s| s.to_str()) {
                    push(name.to_string());
                }
            }
        }
        for abs in [
            "/bin/zsh",
            "/bin/bash",
            "/bin/sh",
            "/usr/bin/zsh",
            "/usr/bin/bash",
        ] {
            if Path::new(abs).exists() {
                push(abs.to_string());
            }
        }
        for name in ["zsh", "bash", "sh"] {
            push(name.to_string());
        }
    }
    #[cfg(windows)]
    {
        for name in ["pwsh.exe", "powershell.exe", "cmd.exe"] {
            push(name.to_string());
        }
    }
    out
}

fn load_or_create_machine_id(state_dir: &Path) -> Result<String> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("创建 Worker 状态目录失败: {}", state_dir.display()))?;
    let path = state_dir.join("machine_id");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let id = format!("m_{}", ulid::Ulid::new());
    ewe_core::copy_store::write_atomic(&path, format!("{id}\n").as_bytes())
        .with_context(|| format!("落盘 machine_id 失败: {}", path.display()))?;
    Ok(id)
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("创建运行目录失败: {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn opt_arg(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn req_arg(args: &[String], flag: &str) -> Result<String> {
    opt_arg(args, flag).ok_or_else(|| anyhow!("缺少必需参数 {flag}"))
}

fn multi_arg(args: &[String], flag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            if let Some(v) = args.get(i + 1) {
                out.push(v.clone());
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_connection_modes() {
        assert_eq!(parse_connection_mode("auto").unwrap(), ConnectionMode::Auto);
        assert_eq!(
            parse_connection_mode("MANAGED").unwrap(),
            ConnectionMode::Managed
        );
        assert_eq!(
            parse_connection_mode("embedded").unwrap(),
            ConnectionMode::Embedded
        );
        assert!(parse_connection_mode("invalid").is_err());
    }

    #[test]
    fn machine_id_persists_with_m_ulid_prefix() {
        let dir = std::env::temp_dir().join(format!("ewe-mid-{}", ulid::Ulid::new()));
        let first = load_or_create_machine_id(&dir).unwrap();
        assert!(first.starts_with("m_"), "{first}");
        let second = load_or_create_machine_id(&dir).unwrap();
        assert_eq!(first, second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_worker_toml_with_defaults_and_section_support() {
        let dir = std::env::temp_dir().join(format!("ewe-wcfg-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("sheepcote");

        // 无配置文件时：自动注入 shell 白名单与 state_dir，不暴露 $HOME
        let default_cfg = load_embedded_worker_config(None, &state, &[dir.clone()]).unwrap();
        assert_eq!(default_cfg.state_dir, state);
        assert!(!default_cfg.allowed_exec_prefixes.is_empty());
        assert_eq!(default_cfg.machine_allowed_roots, vec![dir.clone()]);

        // 支持 [worker] 节格式覆盖
        let cfg_path = dir.join("worker.toml");
        std::fs::write(
            &cfg_path,
            "[worker]\nallowed_exec_prefixes = [[\"echo\"]]\n",
        )
        .unwrap();
        let parsed = load_embedded_worker_config(Some(&cfg_path), &state, &[]).unwrap();
        assert_eq!(parsed.state_dir, state);
        assert_eq!(parsed.allowed_exec_prefixes, vec![vec!["echo".to_string()]]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn embedded_worker_profile_allows_ewe_session_mcps_through_sheepcote_r6() {
        use sheepcote_proto::methods::McpServerSpec;
        use sheepcote_runtime::{HarnessManager, WorkerLocalSandbox};
        use std::collections::BTreeMap;
        use std::sync::RwLock;

        let dir = std::env::temp_dir().join(format!("ewe-r6-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("sheepcote");
        let mut cfg = load_embedded_worker_config(None, &state, &[dir.clone()]).unwrap();

        let pi_profile = normalize_discovered_profile_for_config(AgentProfileConfig {
            kind: "acp".to_string(),
            preset: Some("pi".to_string()),
            binary: Some("/usr/local/bin/pi".to_string()),
            args: vec!["--mode".into(), "rpc".into(), "--acp".into()],
            ..Default::default()
        });
        let claude_profile = normalize_discovered_profile_for_config(AgentProfileConfig {
            kind: "acp".to_string(),
            preset: Some("claude".to_string()),
            binary: Some("/usr/local/bin/claude-code-acp".to_string()),
            ..Default::default()
        });
        assert_eq!(claude_profile.preset.as_deref(), Some("acp"));
        cfg.agent_profiles.insert("pi".to_string(), pi_profile);
        cfg.agent_profiles
            .insert("claude".to_string(), claude_profile);
        cfg.validate().expect("embedded worker config must validate");

        let sb = Arc::new(RwLock::new(WorkerLocalSandbox::new(
            cfg.machine_allowed_roots.clone(),
            cfg.allowed_exec_prefixes.clone(),
            cfg.strip_env_prefixes.clone(),
        )));
        let harness = HarnessManager::new("m_test".to_string(), &cfg, sb);

        let exe = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let specs = vec![
            McpServerSpec::Stdio {
                name: "ewe-orchestrator".to_string(),
                command: exe.clone(),
                args: vec!["orchestrator".into(), "mcp".into()],
                env: BTreeMap::from([(
                    "EWE_ORCHESTRATOR_HANDLE".to_string(),
                    "/tmp/session-2.json".to_string(),
                )]),
            },
            McpServerSpec::Stdio {
                name: "ewe-devtools".to_string(),
                command: exe.clone(),
                args: vec!["dev".into(), "mcp".into()],
                env: BTreeMap::new(),
            },
        ];

        harness
            .bind_session_mcp_servers("pi", "as_test_1", specs.clone())
            .expect("pi profile must allow ewe-orchestrator and ewe-devtools session MCPs");
        harness
            .bind_session_mcp_servers("claude", "as_test_2", specs)
            .expect("claude profile must allow ewe-orchestrator and ewe-devtools session MCPs");
        assert_eq!(harness.get_session_mcp_servers("as_test_1").len(), 2);

        // 旧名 ewe-subagent 与未在白名单中的命令必须被 R6 校验拒绝
        let legacy_specs = vec![McpServerSpec::Stdio {
            name: "ewe-subagent".to_string(),
            command: exe,
            args: vec!["subagent".into(), "mcp".into()],
            env: BTreeMap::new(),
        }];
        assert!(
            harness
                .bind_session_mcp_servers("pi", "as_test_legacy", legacy_specs)
                .is_err(),
            "unlisted legacy ewe-subagent MCP must be rejected by Sheepcote R6"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
