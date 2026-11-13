//! Regression for lifecycle observations while unrelated processes start and exit.

use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

struct Churn {
    stop: Arc<AtomicBool>,
    count: Arc<AtomicUsize>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Churn {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let threads = (0..3)
            .map(|_| {
                let stop = stop.clone();
                let count = count.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let status = Command::new("/bin/true").stdout(Stdio::null()).stderr(Stdio::null()).status();
                        if !status.is_ok_and(|s| s.success()) {
                            break;
                        }
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                })
            })
            .collect();
        Self { stop, count, threads }
    }
}

impl Drop for Churn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

struct ChildGroup(Child);

impl Drop for ChildGroup {
    fn drop(&mut self) {
        // The direct child can exit before its descendants. The process group remains ours
        // until teardown, so always signal it (Codex pty.rs:73; dsh spawn.ts:253).
        unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn independent_hosts_clean_up_under_unrelated_process_churn() {
    let usable = Command::new("bwrap")
        .args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--unshare-pid",
            "--proc",
            "/proc",
            "--die-with-parent",
            "--",
            "true",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !usable {
        return;
    }
    let churn = Churn::start();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "suite::sandbox::separate_hosts_keep_concurrent_sandboxes_protected", "--nocapture"])
        .env_remove("MARE_S7_SHARED_WORKSPACE")
        .env_remove("MARE_S7_HOST_LABEL")
        .env("MARE_S7_CHURN_STARTUP_SYNC", "1")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut child = ChildGroup(child);
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the concurrent sandbox regression timed out under process churn");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(status.success(), "the concurrent sandbox regression failed under process churn: {status}");
    assert!(churn.count.load(Ordering::Relaxed) >= 10, "the fixture did not generate process churn");
}

#[tokio::test]
async fn child_group_drop_kills_descendants_after_direct_exit() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("descendant");
    let child = Command::new("sh")
        .args(["-c", "sleep 60 & echo $! > \"$1\""])
        .arg("fixture")
        .arg(&pid_path)
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut group = ChildGroup(child);
    assert!(group.0.wait().unwrap().success());
    let pid: i32 = std::fs::read_to_string(pid_path).unwrap().trim().parse().unwrap();
    let running = || {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.rsplit_once(") ").is_some_and(|(_, r)| !r.starts_with('Z')))
    };
    assert!(running(), "the descendant must outlive the direct child before cleanup");
    drop(group);
    let deadline = Instant::now() + Duration::from_secs(2);
    while running() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let survived = running();
    if survived {
        // Keep the failure reproducer from leaving its own sleeper behind.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(!survived, "group cleanup must kill the surviving descendant");
}
