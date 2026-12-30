//! Real local Worker and ACP transport, not a Pi or sandbox conformance test.
#![cfg(all(target_os = "linux", feature = "bridge-sheepcote"))]

use anyhow::{Context, Result, ensure};
use ewe_bridges::sheepcote::{
    ConnectionMode, LocalWorkerOptions, Sheepcote,
    exec_v1::{Details, McpServerSpec, Outcome, Reason, control::Control, runtime::AgentRuntime},
    protocol::{Frame, FrameKind, RpcError},
    transport::connect_local_ipc_framed,
};
use ewe_core::{
    bridge::{Bridge, BridgeBusy},
    turn_scheduler::*,
};
use serde_json::{Value, json};
use std::{
    env, fs,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    process,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, net::UnixListener, process::Child, time::timeout};

#[path = "lib/managed_enospc.rs"]
mod enospc;

#[derive(Clone, Copy, PartialEq)]
enum Case {
    SubmitFull,
    StopFull,
    WorkerFull,
    BothFull,
    ReadOnly,
    Legacy,
    Workspace,
    Frozen,
    StaleStart,
    StaleActions,
    CrashBeforeWrite,
    CrashAfterWrite,
    CrashAfterReceipt,
    CrashEqual,
    CrashTail,
}

impl Case {
    fn crashes(self) -> bool {
        matches!(
            self,
            Self::CrashBeforeWrite
                | Self::CrashAfterWrite
                | Self::CrashAfterReceipt
                | Self::CrashEqual
                | Self::CrashTail
        )
    }

    fn worker_fault(self) -> bool {
        matches!(self, Self::WorkerFull | Self::BothFull)
    }

    fn mode(self) -> &'static str {
        match self {
            Self::ReadOnly | Self::SubmitFull => "read_only",
            Self::WorkerFull | Self::BothFull => "storage",
            Self::Legacy => "legacy",
            Self::Workspace => "workspace",
            Self::Frozen | Self::StopFull => "frozen",
            Self::StaleStart => "stale_start",
            Self::StaleActions => "stale_actions",
            Self::CrashBeforeWrite => "before_write",
            Self::CrashAfterWrite => "after_write",
            Self::CrashAfterReceipt => "after_receipt",
            Self::CrashEqual => "equal",
            Self::CrashTail => "tail",
        }
    }
}

#[test]
fn managed_stop_then_submit_once() -> Result<()> {
    run(Case::ReadOnly)
}

#[test]
fn legacy_workspace_busy_during_parent_and_warm_reuse_until_close() -> Result<()> {
    run(Case::Legacy)
}

#[test]
fn managed_workspace_excludes_other_domain_and_reaps_mcp() -> Result<()> {
    run(Case::Workspace)
}

#[test]
fn managed_frozen_writer_reconciles_emergency_stop_on_restart() -> Result<()> {
    run(Case::Frozen)
}

#[test]
fn managed_stale_start_is_rejected_and_fenced_after_handoff() -> Result<()> {
    run(Case::StaleStart)
}

#[test]
fn managed_handoff_rejects_late_cancel_and_permission_reply() -> Result<()> {
    run(Case::StaleActions)
}

#[test]
fn managed_worker_crash_before_mcp_write_does_not_retry_request() -> Result<()> {
    run(Case::CrashBeforeWrite)
}

#[test]
fn managed_worker_crash_after_mcp_write_does_not_replay_effect() -> Result<()> {
    run(Case::CrashAfterWrite)
}

#[test]
fn managed_worker_crash_after_receipt_preserves_confirmed_write() -> Result<()> {
    run(Case::CrashAfterReceipt)
}

#[test]
fn managed_worker_crash_output_equal_cursor_still_reports_truncation() -> Result<()> {
    run(Case::CrashEqual)
}

#[test]
fn managed_worker_crash_output_rollback_preserves_live_text() -> Result<()> {
    run(Case::CrashTail)
}

fn run(case: Case) -> Result<()> {
    // Re-exec before discovery so neither the client nor the daemon sees user profiles.
    if env::var_os("EWE_TEST_MANAGED_CHILD").is_none() {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let mut child = process::Command::new(env::current_exe()?);
        child
            .args([
                "--include-ignored",
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env_clear()
            .env("EWE_TEST_MANAGED_CHILD", "1")
            .env("HOME", root.path())
            .env("TMPDIR", root.path())
            .env("PATH", "/usr/bin:/bin")
            .current_dir(root.path());
        if matches!(case, Case::SubmitFull | Case::StopFull | Case::BothFull) {
            child.env("LD_PRELOAD", enospc::fixture(root.path())?);
        }
        let status = child.status()?;
        ensure!(status.success(), "isolated test failed: {status}");
        ensure!(
            root.path().join("trace").is_file(),
            "ACP fixture did not run"
        );
        return Ok(());
    }
    ensure!(env::current_dir()? == env::temp_dir() && env::var("HOME")? == env::var("TMPDIR")?);
    tokio::runtime::Runtime::new()?.block_on(isolated(case))
}

async fn isolated(case: Case) -> Result<()> {
    let root = env::current_dir()?;
    let config = root.join("config");
    let cwd = root.join("workspace");
    fs::create_dir(&config)?;
    fs::create_dir(&cwd)?;
    fs::create_dir(root.join("scheduler"))?;
    let store = TurnScheduler::open(&root.join("scheduler/store.db"))?;
    let domain = store.domain_id();
    let script = root.join("acp.py");
    fs::write(&script, include_str!("lib/managed_acp.py"))?;
    let other = (case == Case::Workspace)
        .then(|| TurnScheduler::open(&root.join("other.db")))
        .transpose()?;
    let mut roots = vec![cwd];
    let (limits, access) = if case == Case::Legacy {
        let separate = root.join("separate");
        fs::create_dir(&separate)?;
        roots.push(separate);
        (
            "max_concurrent_agent_turns = 3".into(),
            r#"max_access = "read_only""#,
        )
    } else if other.is_some() || case.crashes() {
        let extra = other.as_ref().map_or_else(String::new, |o| {
            format!(r#", "{}" = "default""#, o.domain_id())
        });
        (
            format!(
                r#"max_concurrent_agent_turns = 2
exec_domain_owners = {{ "{domain}" = "default"{extra} }}
allowed_exec_prefixes = [["/usr/bin/python3", "-I", {script:?}, "--mcp"]]"#
            ),
            r#"max_access = "workspace"
exclusive_workspace = true
access_args.workspace = ["--workspace"]
allowed_session_mcp_names = ["probe"]"#,
        )
    } else {
        (
            format!(
                r#"max_concurrent_agent_turns = 1
exec_domain_owners = {{ "{domain}" = "default" }}"#
            ),
            if case == Case::StaleActions {
                r#"max_access = "workspace"
exclusive_workspace = true
access_args.workspace = ["--approval"]"#
            } else {
                r#"max_access = "read_only""#
            },
        )
    };
    fs::write(
        config.join("worker.toml"),
        format!(
            r#"
[worker]
machine_allowed_roots = {roots:?}
{limits}
# Shadow 0.2.4's auto-discovered presets: discovery also searches outside PATH.
[worker.agent_profiles]
pi.binary = "/usr/bin/false"
claude.binary = "/usr/bin/false"
codex.binary = "/usr/bin/false"
gemini.binary = "/usr/bin/false"
opencode.binary = "/usr/bin/false"
cursor.binary = "/usr/bin/false"
kiro.binary = "/usr/bin/false"
[worker.agent_profiles.fixture]
binary = "/usr/bin/python3"
args = ["-I", {script:?}]
managed_execution = true
access_args.read_only = [{read_only:?}]
{access}
"#,
            read_only = if case == Case::Legacy {
                "--legacy"
            } else if case.worker_fault() {
                "--storage"
            } else {
                "--read-only"
            },
        ),
    )?;
    // Let the supervisor adopt our child. Only this handle may be used for the crash.
    let first = if case.crashes() || case.worker_fault() {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_ewe"));
        if case.worker_fault() {
            command.env("LD_PRELOAD", enospc::fixture(&config)?);
        }
        let mut child = command
            .args([
                "_run-worker",
                "--generation",
                "before-crash",
                "--runtime-dir",
            ])
            .arg(root.join("run"))
            .arg("--state-dir")
            .arg(root.join("state/sheepcote"))
            .arg("--config")
            .arg(config.join("worker.toml"))
            .stdin(process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        timeout(Duration::from_secs(10), async {
            while !root.join("run/worker.json").try_exists()? {
                ensure!(
                    child.try_wait()?.is_none(),
                    "Worker exited before readiness"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        Some(child)
    } else {
        None
    };
    let mut options = LocalWorkerOptions::new(config, ConnectionMode::Embedded);
    options.embedded_runtime_dir = Some(root.join("run"));
    options.worker_exe = Some(env!("CARGO_BIN_EXE_ewe").into());
    let worker = Sheepcote::new_with_options(&root.join("state"), None, options)?;
    let mut ready = worker.subscribe_ready();
    worker.start(None);
    // Keep cleanup outside the task so timeouts and assertion panics also stop the daemon.
    let client = worker.clone();
    let result = tokio::spawn(timeout(Duration::from_secs(30), async move {
        ready.changed().await?;
        exercise(&client, store, case, other, first).await?;
        // Stopping the Worker first could mask a leaked process group.
        verify_trace(case)
    }))
    .await;
    worker.shutdown();
    worker.stop_embedded_worker().await?;
    result?.context("managed execution timed out")?
}

fn verify_trace(case: Case) -> Result<()> {
    let status = process::Command::new("/usr/bin/python3")
        .args(["-I", "acp.py", "--verify", case.mode()])
        .status()?;
    ensure!(
        status.success(),
        "invalid ACP trace or process group still present"
    );
    Ok(())
}

async fn legacy_workspace(worker: &Sheepcote) -> Result<()> {
    let root = env::current_dir()?;
    let open = async |dir: &str, parent: Option<&str>| -> Result<String> {
        let session = worker
            .rpc_call(
                "agent.session_open",
                json!({
                    "profile_id":"fixture", "cwd":root.join(dir), "access":"read_only",
                    "parent_session_id":parent,
                }),
            )
            .await?;
        Ok(session["session_id"].as_str().context("session id")?.into())
    };
    let start = async |sid: &str, prompt: &str| {
        worker
            .rpc_call(
                "agent.turn_start",
                json!({
                    "session_id":sid, "prompt":[{"type":"text", "text":prompt}],
                }),
            )
            .await
    };
    let finish = async |turn: Value| -> Result<()> {
        loop {
            let result = worker
                .rpc_call(
                    "agent.turn_get",
                    json!({
                        "session_id":turn["session_id"], "turn_id":turn["turn_id"],
                    }),
                )
                .await?;
            match result["state"].as_str() {
                Some("completed") => return Ok(()),
                Some("running") => tokio::time::sleep(Duration::from_millis(10)).await,
                _ => anyhow::bail!("unexpected turn: {result}"),
            }
        }
    };
    let close = async |sid: &str| -> Result<()> {
        let result = worker
            .rpc_call("agent.session_close", json!({"session_id":sid}))
            .await?;
        ensure!(result["closed"] == true);
        Ok(())
    };
    let refused = async |sid: &str, prompt: &str| -> Result<()> {
        let err = start(sid, prompt)
            .await
            .expect_err("overlapping read-only session admitted");
        let busy = err.downcast::<BridgeBusy>()?;
        assert_eq!(busy.kind(), "workspace_busy");
        assert_eq!(busy.retry_after_ms, Some(500));
        Ok(())
    };

    let parent = open("workspace", None).await?;
    let child = open("workspace", Some(&parent)).await?;
    let peer = open("workspace", None).await?;
    let separate = open("separate", None).await?;
    let barrier = UnixListener::bind("parent.sock")?;
    let first = start(&parent, "A").await?;
    let (gate, _) = barrier.accept().await?;
    refused(&child, "child").await?;
    refused(&peer, "overlap").await?;
    finish(start(&separate, "independent").await?).await?;
    drop(gate);
    finish(first).await?;
    refused(&peer, "warm").await?;
    finish(start(&parent, "reuse").await?).await?;
    close(&parent).await?;
    finish(start(&peer, "released").await?).await?;
    close(&peer).await?;
    close(&separate).await?;
    close(&child).await
}

async fn exercise(
    worker: &Arc<Sheepcote>,
    mut store: TurnScheduler,
    case: Case,
    other: Option<TurnScheduler>,
    first: Option<Child>,
) -> Result<()> {
    if case == Case::Legacy {
        return legacy_workspace(worker).await;
    }
    let domain = store.domain_id();
    let machine_id = worker.machine_id().context("missing local machine")?;
    let control = worker
        .acquire_local_execution(&machine_id, "fixture", domain, store.runtime_id())
        .await
        .unwrap();
    let mut spec = SessionSpec {
        machine_id,
        worker_store_id: control.capabilities().worker_store_id.parse()?,
        profile_id: "fixture".into(),
        cwd: env::current_dir()?.join("workspace").display().to_string(),
        context_fingerprint: "fixture-read-only".into(),
        policy: SessionPolicy::default(),
    };
    let mut servers = Vec::new();
    if case == Case::Workspace || case.crashes() {
        spec.context_fingerprint = "fixture-workspace-probe".into();
        spec.policy.access = SessionAccess::Workspace;
        spec.policy.max_run_tokens = Some(100);
        spec.policy.mcp_names.push("probe".into());
        servers.push(McpServerSpec::Stdio {
            name: "probe".into(),
            command: "/usr/bin/python3".into(),
            args: vec![
                "-I".into(),
                env::current_dir()?.join("acp.py").display().to_string(),
                "--mcp".into(),
            ],
            env: Default::default(),
        });
    }
    if case == Case::StaleActions {
        spec.context_fingerprint = "fixture-workspace-approval".into();
        spec.policy.access = SessionAccess::Workspace;
    }
    let thread_id = store
        .submit(
            domain,
            "user",
            new_id()?,
            &Command::CreateThread { spec: spec.clone() },
        )?
        .target_id;
    if case == Case::StaleStart {
        return late_start(worker, store, control, thread_id, spec).await;
    }
    let submit = |prompt: &str, after_stop| Command::Submit {
        thread_id,
        prompt: prompt.into(),
        after_stop,
    };
    let command_id = new_id()?;
    let (store, control, previous) = if case == Case::StaleActions {
        let a = store.submit(domain, "user", command_id, &submit("A", None))?;
        assert_eq!(a.disposition, Disposition::Accepted);
        let open = control.plan(&mut store, thread_id, &spec)?.unwrap();
        control.record(&mut store, control.execute(open).await.unwrap())?;
        control.release().await.unwrap();
        drop(store);
        let (store, control, start, turn) = late_actions(worker, domain, thread_id, &spec).await?;
        (store, control, Some((a, start, turn)))
    } else {
        (store, control, None)
    };
    let spawn = |store, control| {
        let grant = spec.clone();
        let servers = servers.clone();
        AgentRuntime::spawn_with_mcp(
            store,
            control,
            move |id, subject| {
                (id == thread_id && subject.is_none_or(|s| s == "user")).then(|| grant.clone())
            },
            move |id| {
                assert_eq!(id, thread_id);
                servers.clone()
            },
        )
    };
    if let Some(child) = first {
        if case.worker_fault() {
            return enospc::worker_cancel(
                worker,
                (child, case),
                store,
                control,
                thread_id,
                &spec,
                spawn,
            )
            .await;
        }
        return crash_at_write(
            worker,
            (child, case),
            store,
            control,
            thread_id,
            &spec,
            spawn,
        )
        .await;
    }
    let draft = submit("A", None);
    let runtime = spawn(store, control)?;
    let runtime = if case == Case::SubmitFull {
        let (store, control) =
            enospc::admission(worker, runtime, &spec, thread_id, command_id, &draft).await?;
        spawn(store, control)?
    } else {
        runtime
    };
    let a = runtime.submit(domain, "user", command_id, &draft).await?;
    assert_eq!(a.disposition, Disposition::Accepted);
    if case == Case::SubmitFull {
        assert_eq!(runtime.submit(domain, "user", command_id, &draft).await?, a);
    }
    let running = wait_for(&runtime, thread_id, 0, |run, text| {
        run.turn_id.is_some() && text == Some("out-A")
    })
    .await?;
    assert_eq!(running.runs[0].id, a.target_id);
    assert_eq!(running.runs[0].state, RunState::Running);
    assert!(!running.runs[0].released);
    if matches!(case, Case::Frozen | Case::StopFull) {
        return emergency_restart(worker, runtime, spec, running, case).await;
    }
    if let Some(other) = other {
        assert_workspace_busy(worker, other, spec).await?;
    } else if let Some((original, start, turn)) = previous {
        assert_eq!(a, original);
        let recovered = &running.runs[0];
        assert_eq!(recovered.start_id, Some(start));
        assert_eq!(recovered.turn_id, Some(turn));
        assert!(recovered.cancel_id.is_none());
        assert!(running.permissions.is_empty());
    } else {
        let output = running.runs[0].turns[0].output.as_ref().unwrap();
        assert_ne!(output.input_ack, Some(true));
    }

    let barrier = matches!(case, Case::ReadOnly | Case::SubmitFull)
        .then(|| UnixListener::bind("release.sock"))
        .transpose()?;
    let stop = Command::Stop {
        thread_id,
        run_id: a.target_id,
    };
    let stop = runtime.submit(domain, "user", new_id()?, &stop).await?;
    assert_eq!(stop.disposition, Disposition::Accepted);
    let b = submit("B", Some(stop.command_id));
    let id = new_id()?;
    let receipt = runtime.submit(domain, "user", id, &b).await?;
    assert_eq!(receipt.disposition, Disposition::Accepted);
    assert_eq!(runtime.submit(domain, "user", id, &b).await?, receipt);

    if case == Case::StaleActions {
        // Positive control: the same edit, freshly approved for B, must write once.
        let pending = wait_for(&runtime, thread_id, 1, |run, _| {
            run.state == RunState::Waiting
        })
        .await?;
        let [permission] = pending.permissions.as_slice() else {
            anyhow::bail!("expected only B's permission");
        };
        assert!(pending.runs[0].released);
        assert_eq!(permission.state, PermissionState::Pending);
        assert_eq!(permission.key.run_id, receipt.target_id);
        assert_eq!(Some(permission.key.start_id), pending.runs[1].start_id);
        assert_eq!(Some(permission.key.turn_id), pending.runs[1].turn_id);
        assert_eq!(permission.tool_summary, "edit");
        let allow = Command::AnswerPermission {
            thread_id,
            key: permission.key.clone(),
            decision: PermissionDecision::Allow,
        };
        let answer = runtime.submit(domain, "user", new_id()?, &allow).await?;
        assert_eq!(answer.disposition, Disposition::Accepted);
    }
    if let Some(barrier) = barrier {
        // A has received TERM but cannot exit until we inspect the release gap.
        let (mut gate, _) = barrier.accept().await?;
        let pending = wait_for(&runtime, thread_id, 0, |run, _| run.stop_reason.is_some()).await?;
        let [a, b] = pending.runs.as_slice() else {
            anyhow::bail!("expected A and B during release");
        };
        assert_eq!(a.state, RunState::Settling);
        assert_eq!(a.stop_reason, Some(StopReason::Cancelled));
        assert!(!a.released && !a.turns[0].settled);
        assert_eq!(b.id, receipt.target_id);
        assert_eq!(b.state, RunState::Queued);
        assert!(b.start_id.is_none() && b.turns.is_empty());
        gate.write_all(b"1").await?;
    }

    let done = wait_for(&runtime, thread_id, 1, |run, text| {
        run.released && text == Some("out-B")
    })
    .await?;
    assert_eq!(done.runs.len(), 2);
    assert_eq!(done.runs[0].state, RunState::Stopped);
    assert_eq!(done.runs[0].stop_reason, Some(StopReason::Cancelled));
    assert_eq!(done.runs[1].id, receipt.target_id);
    assert_eq!(done.runs[1].state, RunState::Succeeded);
    assert_eq!(done.runs[1].stop_reason, Some(StopReason::Completed));
    for run in &done.runs {
        assert_eq!(run.turns.len(), 1);
        assert!(run.released && run.turns[0].settled);
        assert_eq!(run.effects, Some(Effects::Confirmed));
        assert_eq!(run.turns[0].output.as_ref().unwrap().input_ack, Some(true));
    }
    if case == Case::Workspace {
        let b = &done.runs[1];
        assert_eq!(
            b.turns[0].usage,
            Some(TokenUsage {
                input_tokens: 11,
                output_tokens: 3,
                context_tokens: Some(31),
                context_limit: Some(4096),
            })
        );
        assert_eq!(b.tokens_remaining, Some(86));
    }
    runtime.shutdown().await
}

fn control_scope(store: &TurnScheduler, spec: &SessionSpec, generation: &str) -> Value {
    json!({
        "machine_id": spec.machine_id, "worker_store_id": spec.worker_store_id,
        "domain_id": store.domain_id(), "runtime_id": store.runtime_id(),
        "control_generation": generation
    })
}

async fn late_start(
    worker: &Sheepcote,
    mut store: TurnScheduler,
    old: Control,
    thread_id: Uuid,
    spec: SessionSpec,
) -> Result<()> {
    let domain = store.domain_id();
    let submit = |prompt: &str| Command::Submit {
        thread_id,
        prompt: prompt.into(),
        after_stop: None,
    };
    let connection = worker.subscribe_ready();
    let a = store.submit(domain, "user", new_id()?, &submit("A"))?;
    assert_eq!(a.disposition, Disposition::Accepted);
    let open = old.plan(&mut store, thread_id, &spec)?.unwrap();
    old.record(&mut store, old.execute(open).await.unwrap())?;
    let delayed = old.plan(&mut store, thread_id, &spec)?.unwrap();
    let start = store.active_start(thread_id)?.unwrap();

    // Release the fresh domain's first grant on the wire. Control::release would
    // reject the delayed Step locally instead of exercising the Worker's fence.
    let previous = store.runtime_id();
    let released = worker
        .rpc_call(
            "agent.exec.control_release",
            json!({"request_id": new_id()?, "scope": control_scope(&store, &spec, "1")}),
        )
        .await?;
    assert_eq!(released["released"], true);
    drop(store);
    let store = TurnScheduler::open(&env::current_dir()?.join("scheduler/store.db"))?;
    assert_eq!(store.domain_id(), domain);
    assert_ne!(store.runtime_id(), previous);
    let control = worker
        .acquire_local_execution(
            &spec.machine_id,
            &spec.profile_id,
            domain,
            store.runtime_id(),
        )
        .await
        .unwrap();
    let err = old
        .execute(delayed)
        .await
        .err()
        .expect("accepted old Start");
    assert!(tokio::time::Instant::now() < old.renew_at());
    assert_eq!(err.reason, Reason::StaleControl);
    assert_eq!(err.outcome, Outcome::Unknown);
    assert_eq!(err.operation_id, Some(start.to_string()));

    let current = control_scope(&store, &spec, "2");
    let runtime = AgentRuntime::spawn(store, control, move |id, _| {
        (id == thread_id).then(|| spec.clone())
    })?;
    let fenced = wait_for(&runtime, thread_id, 0, |run, _| {
        run.state == RunState::Failed
    })
    .await?;
    let run = &fenced.runs[0];
    assert_eq!(run.id, a.target_id);
    assert_eq!(run.start_id, Some(start));
    assert!(run.turn_id.is_none() && !run.released);
    assert!(run.cancel_id.is_some() && run.turns[0].settled);
    let receipt = worker
        .rpc_call(
            "agent.exec.get_operation",
            json!({"scope": current, "operation_id": start}),
        )
        .await?;
    assert!(!connection.has_changed()?);
    assert_eq!(receipt["operation_id"], start.to_string());
    assert_eq!(receipt["status"], "prevented");
    assert_eq!(receipt["value"]["start_id"], receipt["operation_id"]);

    let b = runtime
        .submit(domain, "user", new_id()?, &submit("B"))
        .await?;
    assert_eq!(b.disposition, Disposition::Accepted);
    let done = wait_for(&runtime, thread_id, 1, |run, text| {
        run.released && text == Some("out-B")
    })
    .await?;
    assert_eq!(done.runs.len(), 2);
    assert_eq!(done.runs[0].turns.len(), 1);
    assert_eq!(done.runs[1].id, b.target_id);
    assert_eq!(done.runs[1].turns.len(), 1);
    assert_eq!(done.runs[1].state, RunState::Succeeded);
    assert_eq!(done.runs[1].effects, Some(Effects::Confirmed));
    runtime.shutdown().await
}

// Keep the former controller's IPC open: a released Control would reject
// the writes before they reach the Worker.
async fn late_actions(
    worker: &Sheepcote,
    domain: Uuid,
    thread: Uuid,
    spec: &SessionSpec,
) -> Result<(TurnScheduler, Control, Uuid, Uuid)> {
    let path = env::current_dir()?.join("scheduler/store.db");
    let mut store = TurnScheduler::open(&path)?;
    let (ipc, _) = connect_local_ipc_framed(&env::current_dir()?.join("run"), "old-ewe").await?;
    let (mut reader, mut writer) = ipc.into_split();
    let mut call = async |method: &str, params: Value| -> Result<Value> {
        let id = new_id()?.to_string();
        let request = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        writer
            .write_frame(Frame::data(0, serde_json::to_vec(&request)?))
            .await?;
        writer.flush().await?;
        let frame = reader.next_frame().await?.context("controller closed")?;
        assert_eq!((frame.channel, frame.kind), (0, FrameKind::Data));
        let reply: Value = serde_json::from_slice(&frame.payload)?;
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], id);
        Ok(reply)
    };
    let mut scope = json!({
        "machine_id":spec.machine_id, "worker_store_id":spec.worker_store_id,
        "domain_id":domain, "runtime_id":store.runtime_id(), "request_id":new_id()?
    });
    let sent = tokio::time::Instant::now();
    let grant = call("agent.exec.control_acquire", scope.clone()).await?;
    let grant = &grant["result"];
    scope.as_object_mut().unwrap().remove("request_id");
    scope["control_generation"] = grant["control_generation"].clone();
    let window = &grant["window_id"];
    let delivery = Delivery {
        domain_id: domain,
        runtime_id: store.runtime_id(),
        control_generation: grant["control_generation"].as_str().unwrap().parse()?,
        window_id: serde_json::from_value(window.clone())?,
    };
    let SessionStep::Bound(target) = store.session_step(thread, spec, delivery, false)? else {
        anyhow::bail!("missing original binding");
    };
    let Some(Dispatch::Start { start_id, prompt }) =
        store.claim(thread, &target, delivery, true)?
    else {
        anyhow::bail!("missing A");
    };
    let binding = json!({"session_id":target.session_id,
        "binding_generation":target.binding_generation.to_string()});
    let started = call("agent.exec.start", json!({
        "scope":scope, "window_id":window, "operation_id":start_id, "binding":binding,
        "prompt":[{"type":"text", "text":prompt}], "access":"workspace", "approval_mode":"interactive"
    })).await?;
    assert_eq!(started["result"]["status"], "accepted");
    assert_eq!(started["result"]["value"]["start_id"], start_id.to_string());
    let turn: Uuid = serde_json::from_value(started["result"]["value"]["turn_id"].clone())?;
    let pending = loop {
        let inspect = call(
            "agent.exec.inspect_session",
            json!({"scope":scope,"binding":binding}),
        )
        .await?;
        let state = &inspect["result"];
        assert_eq!(state["active_start_id"], start_id.to_string());
        if let Some(p) = state["pending_permissions"].get(0) {
            break p.clone();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(pending["state"], "pending");
    assert_eq!(pending["start_id"], start_id.to_string());
    assert_eq!(pending["turn_id"], turn.to_string());
    assert_eq!(pending["tool_summary"], "edit");
    let permission_id: Uuid = serde_json::from_value(pending["permission_id"].clone())?;
    assert_eq!(pending["permission_revision"], "1");
    let cancel = json!({"scope":scope, "window_id":window, "operation_id":new_id()?,
        "target_start_id":start_id, "reason":"user_stop", "binding":binding});
    let allow = json!({"scope":scope, "window_id":window, "operation_id":new_id()?,
        "start_id":start_id, "turn_id":turn, "permission_id":permission_id,
        "permission_revision":pending["permission_revision"], "decision":"allow"});
    let released = call(
        "agent.exec.control_release",
        json!({"scope":scope,"request_id":new_id()?}),
    )
    .await?;
    assert_eq!(released["result"]["released"], true);
    drop(store);

    // The new runtime must recover A by its claimed Start, not send another prompt.
    let store = TurnScheduler::open(&path)?;
    assert_ne!(store.runtime_id(), delivery.runtime_id);
    let control = worker
        .acquire_local_execution(
            &spec.machine_id,
            &spec.profile_id,
            domain,
            store.runtime_id(),
        )
        .await
        .unwrap();
    for (method, request) in [
        ("agent.exec.cancel", cancel),
        ("agent.exec.permission_reply", allow),
    ] {
        let response = call(method, request.clone()).await?;
        let details = &response["error"]["data"]["details"];
        assert_eq!(details["reason"], "stale_control", "{method}");
        assert_eq!(details["outcome"], "unknown");
        assert_eq!(details["operation_id"], request["operation_id"]);
        if method == "agent.exec.cancel" {
            assert_eq!(details["target_start_id"], start_id.to_string());
        }
    }
    assert!(sent.elapsed().as_millis() < grant["window_ms"].as_u64().unwrap() as u128);
    assert!(unix_ms()? < pending["expires_at_ms"].as_i64().unwrap());
    scope["runtime_id"] = json!(store.runtime_id());
    scope["control_generation"] = json!((delivery.control_generation + 1).to_string());
    let receipt = worker
        .rpc_call(
            "agent.exec.get_operation",
            json!({
                "scope":scope, "operation_id":start_id
            }),
        )
        .await?;
    assert_eq!(receipt["operation_id"], start_id.to_string());
    assert_eq!(receipt["status"], "accepted");
    let execution = &receipt["execution"];
    assert_eq!(execution["start_id"], start_id.to_string());
    assert_eq!(execution["turn_id"], turn.to_string());
    assert_eq!(execution["cancel_requested"], false);
    assert_eq!(execution["released"], false);
    Ok((store, control, start_id, turn))
}

async fn crash_at_write(
    worker: &Arc<Sheepcote>,
    (mut child, case): (Child, Case),
    store: TurnScheduler,
    control: Control,
    thread_id: Uuid,
    spec: &SessionSpec,
    spawn: impl Fn(TurnScheduler, Control) -> Result<AgentRuntime>,
) -> Result<()> {
    let written = case != Case::CrashBeforeWrite;
    let committed = case == Case::CrashAfterReceipt;
    let effects = if committed { "confirmed" } else { "unknown" };
    let barrier = UnixListener::bind(format!("{}.sock", case.mode()))?;
    let domain = store.domain_id();
    let previous = store.runtime_id();
    let old = control_scope(&store, spec, "1");
    let runtime = spawn(store, control)?;
    let submit = |prompt: &str| Command::Submit {
        thread_id,
        prompt: prompt.into(),
        after_stop: None,
    };
    let a = runtime
        .submit(domain, "user", new_id()?, &submit("A"))
        .await?;
    let b = runtime
        .submit(domain, "user", new_id()?, &submit("B"))
        .await?;
    assert_eq!(a.disposition, Disposition::Accepted);
    assert_eq!(b.disposition, Disposition::Accepted);
    let (mut gate, _) = barrier.accept().await?;
    let running = wait_for(&runtime, thread_id, 0, |run, text| {
        run.turn_id.is_some()
            && (!written
                || run.turns[0]
                    .output
                    .as_ref()
                    .is_some_and(|o| o.input_ack == Some(true)))
            && (!committed || text == Some("out-A"))
    })
    .await?;
    assert_eq!(running.runs[1].state, RunState::Queued);
    let start = running.runs[0].start_id.unwrap();
    let turn = running.runs[0].turn_id.unwrap();
    let get = async |scope: &Value| {
        worker
            .rpc_call(
                "agent.exec.get_operation",
                json!({"scope":scope, "operation_id":start}),
            )
            .await
    };
    let prior = get(&old).await?;
    assert_eq!(prior["operation_id"], start.to_string());
    assert_eq!(prior["status"], "accepted");
    assert_eq!(prior["value"]["turn_id"], turn.to_string());
    let execution = &prior["execution"];
    if committed {
        assert_eq!(execution["phase"], "finished");
        assert_eq!(execution["stop_reason"], "completed");
    } else {
        // Enqueuing the Prompt can advance invoking to running before the ACP reply.
        assert!(matches!(
            execution["phase"].as_str(),
            Some("invoking" | "running")
        ));
        assert!(execution["stop_reason"].is_null());
    }
    assert_eq!(execution["input_ack"] == true, written);
    assert_eq!(execution["cancel_requested"], false);
    assert_eq!(execution["effects"], effects);
    assert_eq!(execution["released"], false);
    assert_eq!(fs::exists("workspace/writes")?, written);
    let output_crash = matches!(case, Case::CrashEqual | Case::CrashTail);
    let live = if output_crash {
        // The fixture cannot emit this delta until input_ack is durable.
        let tail = case == Case::CrashTail;
        if tail {
            gate.write_all(b"1").await?;
        }
        let snapshot = wait_for(&runtime, thread_id, 0, |run, text| {
            let out = run.turns[0].output.as_ref().unwrap();
            if tail {
                text == Some("out-A")
            } else {
                execution["last_seq"] == out.cursor
            }
        })
        .await?;
        let out = snapshot.runs[0].turns[0].output.as_ref().unwrap();
        assert!(!out.truncated && out.final_seq.is_none());
        assert_eq!(get(&old).await?["execution"]["last_seq"], out.cursor);
        assert_eq!(execution["last_seq"] != out.cursor, tail);
        Some(out.cursor.clone())
    } else {
        None
    };
    let ready = kill_first(worker, &mut child).await?;
    assert!(runtime.shutdown().await.is_err());

    // Exercise both boot paths: an exited group, and a live writer whose exit
    // must be proved by a later targeted Stop. Neither proves the write outcome.
    let held = case == Case::CrashAfterWrite;
    let gate = if held {
        Some(gate)
    } else {
        drop(gate);
        verify_trace(case)?;
        None
    };
    restart_worker(worker, ready).await?;
    let (store, control) = reopen(worker, spec, domain).await?;
    assert_ne!(store.runtime_id(), previous);
    let current = control_scope(&store, spec, "2");
    let recovered = get(&current).await?;
    assert_eq!(recovered["operation_id"], prior["operation_id"]);
    assert_eq!(recovered["status"], "accepted");
    assert_eq!(recovered["value"], prior["value"]);
    let state = &recovered["execution"];
    assert_eq!(state["start_id"], start.to_string());
    assert_eq!(state["turn_id"], turn.to_string());
    assert_eq!(state["input_ack"], execution["input_ack"]);
    assert_eq!(state["effects"], effects);
    if held {
        assert_eq!(state["phase"], "unknown");
        assert!(state["stop_reason"].is_null());
    } else {
        assert_eq!(state["phase"], "finished");
        assert_eq!(
            state["stop_reason"],
            if committed {
                "completed"
            } else {
                "interrupted"
            }
        );
    }
    assert_eq!(state["released"], !held);
    if let Some(cursor) = &live {
        assert_eq!(state["last_seq"], execution["last_seq"]);
        let attach = async |after: &Value| {
            worker
                .rpc_call(
                    "agent.exec.output_attach",
                    json!({
                        "scope":current, "start_id":start, "after_seq":after,
                    }),
                )
                .await
        };
        if case == Case::CrashTail {
            let gap = attach(&json!(cursor))
                .await
                .unwrap_err()
                .downcast::<RpcError>()?;
            let details: Details = serde_json::from_value(
                gap.data
                    .and_then(|data| data.details)
                    .context("missing gap reason")?,
            )?;
            assert_eq!(details.reason, Reason::CursorGap);
            assert_eq!(details.outcome, Outcome::Unknown);
        }
        let header = attach(&state["last_seq"]).await?;
        assert_eq!(header["last_seq"], state["last_seq"]);
        assert_eq!(header["truncated"], true);
    }
    let runtime = spawn(store, control)?;
    assert_eq!(
        runtime
            .submit(domain, "user", a.command_id, &submit("A"))
            .await?,
        a
    );
    if let Some(gate) = gate {
        drop(gate);
        verify_trace(case)?;
        let stop = Command::Stop {
            thread_id,
            run_id: a.target_id,
        };
        assert_eq!(
            runtime
                .submit(domain, "user", new_id()?, &stop)
                .await?
                .disposition,
            Disposition::Accepted
        );
    }
    let done = wait_for(&runtime, thread_id, 0, |run, _| {
        run.released && (!output_crash || run.turns[0].output.as_ref().is_some_and(|o| o.blocked))
    })
    .await?;
    let [run, queued] = done.runs.as_slice() else {
        anyhow::bail!("unexpected replay")
    };
    assert_eq!(run.id, a.target_id);
    assert_eq!(run.start_id, Some(start));
    assert_eq!(run.turn_id, Some(turn));
    assert_eq!(run.turns.len(), 1);
    assert_eq!(run.turns[0].settled, committed);
    assert_eq!(run.cancel_id.is_some(), held);
    assert_eq!(queued.id, b.target_id);
    assert_eq!(queued.state, RunState::Held);
    assert!(queued.start_id.is_none() && queued.turns.is_empty());
    if let Some(cursor) = live {
        let out = run.turns[0].output.as_ref().unwrap();
        assert_eq!(out.cursor, cursor);
        assert_eq!(out.text, if case == Case::CrashTail { "out-A" } else { "" });
        assert_eq!(out.recovery_seq.as_deref(), state["last_seq"].as_str());
        assert!(out.truncated && out.final_seq.is_none());
    }
    if committed {
        assert_eq!(run.stop_reason, Some(StopReason::Completed));
        assert_eq!(run.effects, Some(Effects::Confirmed));
        assert_eq!(run.state, RunState::Succeeded);
        assert_eq!(run.turns[0].output.as_ref().unwrap().text, "out-A");
    } else {
        check_interrupted(worker, current, &done, start).await?;
    }
    runtime.shutdown().await
}

async fn reopen(
    worker: &Sheepcote,
    spec: &SessionSpec,
    domain: Uuid,
) -> Result<(TurnScheduler, Control)> {
    let store = TurnScheduler::open(&env::current_dir()?.join("scheduler/store.db"))?;
    assert_eq!(store.domain_id(), domain);
    let control = worker
        .acquire_local_execution(
            &spec.machine_id,
            &spec.profile_id,
            domain,
            store.runtime_id(),
        )
        .await
        .unwrap();
    assert_eq!(
        control.capabilities().worker_store_id,
        spec.worker_store_id.to_string()
    );
    Ok((store, control))
}

async fn inventory(worker: &Sheepcote, scope: Value) -> Result<Vec<Value>> {
    let list = worker
        .rpc_call("agent.exec.list_unsettled", json!({"scope":scope}))
        .await?;
    assert!(list["next_page_token"].is_null());
    list["items"]
        .as_array()
        .cloned()
        .context("missing Worker inventory")
}

async fn check_interrupted(
    worker: &Sheepcote,
    scope: Value,
    done: &Snapshot,
    start: Uuid,
) -> Result<()> {
    let run = &done.runs[0];
    assert_eq!(run.stop_reason, Some(StopReason::Interrupted));
    assert_eq!(run.effects, Some(Effects::Unknown));
    assert_eq!(run.state, RunState::Settling);
    assert!(!run.turns[0].settled);
    assert_eq!(done.blocked_reason.as_deref(), Some("effects_unknown"));
    let items = inventory(worker, scope).await?;
    let pending = items
        .iter()
        .find(|op| op["operation_id"] == start.to_string())
        .context("missing unsettled Start")?;
    assert_eq!(pending["execution"]["released"], true);
    assert_eq!(pending["execution"]["effects"], "unknown");
    Ok(())
}

async fn kill_first(
    worker: &Sheepcote,
    child: &mut Child,
) -> Result<tokio::sync::watch::Receiver<()>> {
    assert_eq!(
        worker.rpc_call("system.status", json!({})).await?["generation"],
        "before-crash"
    );
    let ready = worker.subscribe_ready();
    child.start_kill()?;
    assert_eq!(child.wait().await?.signal(), Some(9));
    Ok(ready)
}

async fn restart_worker(
    worker: &Arc<Sheepcote>,
    mut ready: tokio::sync::watch::Receiver<()>,
) -> Result<()> {
    let generation = worker.update_embedded_worker().await?;
    ready.changed().await?;
    assert_ne!(generation, "before-crash");
    assert_eq!(
        worker.rpc_call("system.status", json!({})).await?["generation"],
        generation
    );
    Ok(())
}

async fn emergency_restart(
    worker: &Sheepcote,
    runtime: AgentRuntime,
    spec: SessionSpec,
    running: Snapshot,
    case: Case,
) -> Result<()> {
    let domain = running.domain_id;
    let thread_id = running.thread_id;
    let a = &running.runs[0];
    let start = a.start_id.unwrap();
    let plan = Command::PlanNextTurn {
        thread_id,
        run_id: a.id,
        after_turn_id: a.turn_id.unwrap(),
        prompt: "A2".into(),
    };
    let queued = Command::Submit {
        thread_id,
        prompt: "B".into(),
        after_stop: None,
    };
    for command in [plan, queued] {
        let receipt = runtime.submit(domain, "user", new_id()?, &command).await?;
        assert_eq!(receipt.disposition, Disposition::Accepted);
    }
    let stop_id = new_id()?;
    let stop = Command::Stop {
        thread_id,
        run_id: a.id,
    };
    if case == Case::Frozen {
        fs::rename("scheduler", "moved")?;
        assert!(
            runtime
                .submit(domain, "user", stop_id, &stop)
                .await
                .is_err()
        );
    } else {
        enospc::fail_stop(&runtime, &running, stop_id, &stop).await?;
    }
    assert_eq!(
        runtime
            .emergency_stop(domain, "user", thread_id, a.id, start)
            .await?,
        CancelDisposition::Requested
    );
    assert!(!runtime.snapshot(thread_id).await?.runs[0].released);
    assert!(runtime.shutdown().await.is_err());

    if case == Case::Frozen {
        fs::rename("moved", "scheduler")?;
    } else {
        fs::remove_file("wal.hit")?;
    }
    let (store, control) = reopen(worker, &spec, domain).await?;
    assert!(store.receipt(domain, "user", stop_id)?.is_none());
    let prior = store.snapshot(thread_id)?;
    assert_eq!(prior.runs[0].next_prompt.as_deref(), Some("A2"));
    assert!(prior.runs[0].cancel_id.is_none() && !prior.runs[0].stopping);
    assert_eq!(prior.runs[1].state, RunState::Queued);
    let scope = control_scope(&store, &spec, "2");
    let items = inventory(worker, scope).await?;
    let cancel = items
        .iter()
        .find(|r| r["value"]["target_start_id"] == start.to_string())
        .context("missing emergency Cancel")?;
    assert_eq!(cancel["status"], "committed");
    assert_eq!(cancel["value"]["reason"], "emergency");
    assert_eq!(cancel["value"]["disposition"], "requested");
    let runtime = AgentRuntime::spawn(store, control, move |id, _| {
        (id == thread_id).then(|| spec.clone())
    })?;
    let done = wait_for(&runtime, thread_id, 0, |run, _| {
        run.released && run.state == RunState::Stopped
    })
    .await?;
    let recovered = &done.runs[0];
    assert_eq!(recovered.id, a.id);
    assert_eq!(recovered.start_id, Some(start));
    assert_eq!(recovered.turn_id, a.turn_id);
    assert_eq!(recovered.state, RunState::Stopped);
    assert_eq!(recovered.stop_reason, Some(StopReason::Cancelled));
    assert_eq!(recovered.effects, Some(Effects::Confirmed));
    assert!(recovered.next_prompt.is_none());
    assert_eq!(recovered.turns.len(), 1);
    assert!(recovered.turns[0].settled);
    assert_eq!(done.runs.len(), 2);
    assert_eq!(done.runs[1].id, prior.runs[1].id);
    assert_eq!(done.runs[1].state, RunState::Held);
    assert!(done.runs[1].turns.is_empty());
    runtime.shutdown().await
}

// Send one competing Start, without a retry timer racing A's release.
async fn assert_workspace_busy(
    worker: &Sheepcote,
    mut other: TurnScheduler,
    mut spec: SessionSpec,
) -> Result<()> {
    let domain = other.domain_id();
    let control = worker
        .acquire_local_execution(
            &spec.machine_id,
            &spec.profile_id,
            domain,
            other.runtime_id(),
        )
        .await
        .unwrap();
    spec.policy.mcp_names.clear();
    spec.context_fingerprint = "fixture-workspace-no-tools".into();
    let thread_id = other
        .submit(
            domain,
            "user",
            new_id()?,
            &Command::CreateThread { spec: spec.clone() },
        )?
        .target_id;
    let command = Command::Submit {
        thread_id,
        prompt: "competing writer".into(),
        after_stop: None,
    };
    let run = other.submit(domain, "user", new_id()?, &command)?;
    assert_eq!(run.disposition, Disposition::Accepted);
    for _ in ["open", "start"] {
        let step = control.plan(&mut other, thread_id, &spec)?.unwrap();
        control.record(&mut other, control.execute(step).await.unwrap())?;
    }
    let snapshot = other.snapshot(thread_id)?;
    let turns = &snapshot.runs[0].turns;
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].resource_rejection, Some(Resource::WorkspaceBusy));
    assert!(turns[0].settled && turns[0].turn_id.is_none());
    control.release().await.unwrap();
    Ok(())
}

async fn wait_for(
    runtime: &AgentRuntime,
    thread: Uuid,
    index: usize,
    done: impl Fn(&Run, Option<&str>) -> bool,
) -> Result<Snapshot> {
    let mut changes = runtime.subscribe();
    loop {
        let snapshot = runtime.snapshot(thread).await?;
        let run = &snapshot.runs[index];
        let output = run.turns.first().and_then(|t| t.output.as_ref());
        if done(run, output.map(|o| o.text.as_str())) {
            return Ok(snapshot);
        }
        ensure!(
            run.state != RunState::Failed,
            "{}",
            serde_json::to_string(&snapshot)?
        );
        changes.changed().await?;
        ensure!(changes.borrow().is_some(), "driver exited");
    }
}
