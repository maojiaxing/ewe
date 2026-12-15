#![cfg(all(feature = "bridge-sheepcote", debug_assertions))]

use ewe_bridges::sheepcote::transport::{
    EXIT_WITH_PARENT_FLAG, OwnedChildProcess, WorkerLockGuard, connect_local_ipc_framed,
};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn free_loopback_addr() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().to_string()
}

async fn wait_for_worker_ipc(sheepcote_dir: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if connect_local_ipc_framed(sheepcote_dir, "lifecycle-test")
            .await
            .is_ok()
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "等待 Sheepcote Worker LocalIpc 就绪超时: {}",
            sheepcote_dir.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_worker_stopped(sheepcote_dir: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(lock)) = WorkerLockGuard::try_acquire(sheepcote_dir) {
            drop(lock);
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Sheepcote Worker 未在预期时间内随父进程销毁（worker.lock 仍被占用）: {}",
            sheepcote_dir.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn internal_worker_with_exit_with_parent_stops_when_parent_pipe_closes() {
    let root = unique_temp_dir("ewe_worker_pipe_eof");
    let sheepcote_dir = root.join("sheepcote");
    std::fs::create_dir_all(&sheepcote_dir).unwrap();

    let exe = env!("CARGO_BIN_EXE_ewe");
    let child = Command::new(exe)
        .args([
            "--internal-worker",
            "--state-dir",
            sheepcote_dir.to_str().unwrap(),
            EXIT_WITH_PARENT_FLAG,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn --internal-worker failed");
    let owned = OwnedChildProcess::new(child, "test-worker");

    wait_for_worker_ipc(&sheepcote_dir, Duration::from_secs(5)).await;
    assert!(
        WorkerLockGuard::try_acquire(&sheepcote_dir)
            .unwrap()
            .is_none(),
        "运行中的 Worker 应持有 worker.lock"
    );

    // 销毁托管句柄（关闭 stdin 管道写端并等待回收）
    drop(owned);

    wait_for_worker_stopped(&sheepcote_dir, Duration::from_secs(3)).await;
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(feature = "web")]
#[tokio::test]
async fn debug_ewe_process_destroys_sheepcote_worker_even_on_hard_kill() {
    let root = unique_temp_dir("ewe_worker_hard_kill");
    let cfg_dir = root.join("config");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let sheepcote_dir = state_dir.join("sheepcote");
    let addr = free_loopback_addr();

    let exe = env!("CARGO_BIN_EXE_ewe");
    let mut ewe_child = Command::new(exe)
        .args([
            "web",
            "--addr",
            &addr,
            "--defaults-dir",
            concat!(env!("CARGO_MANIFEST_DIR"), "/defaults"),
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--cache-dir",
            cache_dir.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ewe web failed");

    wait_for_worker_ipc(&sheepcote_dir, Duration::from_secs(10)).await;
    assert!(
        WorkerLockGuard::try_acquire(&sheepcote_dir)
            .unwrap()
            .is_none(),
        "ewe 自动拉起的 Worker 应持有 worker.lock"
    );

    // 模拟宿主进程异常崩溃 / IDE 强杀（SIGKILL，不会执行任何 Drop）
    let _ = ewe_child.kill();
    let _ = ewe_child.wait();

    // 非 release 模式下 Worker 感知父进程 stdin EOF 后应自动退出并释放 worker.lock
    wait_for_worker_stopped(&sheepcote_dir, Duration::from_secs(5)).await;
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(all(unix, feature = "web"))]
#[tokio::test]
async fn debug_ewe_process_destroys_sheepcote_worker_on_sigterm() {
    let root = unique_temp_dir("ewe_worker_sigterm");
    let cfg_dir = root.join("config");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let sheepcote_dir = state_dir.join("sheepcote");
    let addr = free_loopback_addr();

    let exe = env!("CARGO_BIN_EXE_ewe");
    let mut ewe_child = Command::new(exe)
        .args([
            "web",
            "--addr",
            &addr,
            "--defaults-dir",
            concat!(env!("CARGO_MANIFEST_DIR"), "/defaults"),
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--cache-dir",
            cache_dir.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ewe web failed");

    wait_for_worker_ipc(&sheepcote_dir, Duration::from_secs(10)).await;

    // 发送 SIGTERM 模拟优雅退出
    let pid = ewe_child.id() as i32;
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGTERM: i32 = 15;
    assert_eq!(unsafe { kill(pid, SIGTERM) }, 0);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = ewe_child.try_wait().unwrap() {
            assert!(status.success(), "ewe 收到 SIGTERM 应优雅退出: {status}");
            break;
        }
        assert!(Instant::now() < deadline, "等待 ewe 优雅退出超时");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // ewe 退出返回时，非 release 模式托管的 Worker 应已同步销毁
    wait_for_worker_stopped(&sheepcote_dir, Duration::from_secs(3)).await;
    let _ = std::fs::remove_dir_all(&root);
}
