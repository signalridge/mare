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
        if self.0.try_wait().ok().flatten().is_none() {
            unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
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
