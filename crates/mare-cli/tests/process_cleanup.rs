//! Invariant (SPEC §8 #5): child processes are cleaned up completely — the whole process tree
//! (grandchildren included) ends on timeout, on cancel, on `job:kill()` and when a job handle
//! is dropped. One test fn: MARE_HOME is process-wide.

#![cfg(unix)]

use std::path::Path;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

async fn host(home: &Path, cwd: &Path) -> std::sync::Arc<Host> {
    unsafe { std::env::set_var("MARE_HOME", home) };
    Host::new(HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config: serde_json::json!({ "model": "faux/echo" }),
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({}),
        no_user_plugins: true,
    })
    .await
    .unwrap()
}

/// `kill -0 pid` succeeds while the process exists (zombies of other parents excluded: the
/// grandchild is reparented to init, which reaps it).
fn alive(pid: &str) -> bool {
    std::process::Command::new("kill").args(["-0", pid]).status().is_ok_and(|s| s.success())
}

fn wait_dead(pid: &str) -> bool {
    for _ in 0..40 {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

#[tokio::test]
async fn process_trees_are_cleaned_up() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();
    let h = host(home.path(), &cwd).await;
    // each case starts a background grandchild, records its pid, then blocks
    let spawn_tree = |name: &str| format!("sleep 120 & echo $! > {}/{name}.pid; wait", cwd.display());
    h.lua().globals().set("TIMEOUT", spawn_tree("timeout")).unwrap();
    h.lua().globals().set("CANCEL", spawn_tree("cancel")).unwrap();
    h.lua().globals().set("KILL", spawn_tree("kill")).unwrap();
    h.lua().globals().set("DROP", spawn_tree("drop")).unwrap();
    let pid = |name: &str| -> String {
        for _ in 0..40 {
            if let Ok(s) = std::fs::read_to_string(cwd.join(format!("{name}.pid")))
                && !s.trim().is_empty()
            {
                return s.trim().to_string();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("{name}: grandchild never started");
    };

    let (timed_out, cancelled): (bool, bool) = h
        .lua()
        .load(
            r#"
        local a = mare.proc.run({ cmd = "sh", args = { "-c", TIMEOUT }, timeout_ms = 300 })
        local tok = mare.task.token()
        mare.task.spawn(function() mare.task.sleep(300); tok:cancel() end)
        local b = mare.proc.run({ cmd = "sh", args = { "-c", CANCEL }, cancel = tok })
        return a.timed_out, b.cancelled
    "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert!(timed_out && cancelled);
    for case in ["timeout", "cancel"] {
        let p = pid(case);
        assert!(wait_dead(&p), "{case}: grandchild {p} survived");
    }

    // background jobs: kill() and a dropped handle both end the whole tree
    h.lua()
        .load(
            r#"
        J = mare.proc.start({ cmd = "sh", args = { "-c", KILL } })
        local d = mare.proc.start({ cmd = "sh", args = { "-c", DROP } })
        mare.task.sleep(200)
        J:kill("KILL")
        d = nil
        collectgarbage("collect"); collectgarbage("collect")
    "#,
        )
        .exec_async()
        .await
        .unwrap();
    for case in ["kill", "drop"] {
        let p = pid(case);
        assert!(wait_dead(&p), "{case}: grandchild {p} survived");
    }
    h.shutdown().await;
}
