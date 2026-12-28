use std::time::Duration;

use tokio::io::AsyncReadExt as _;

use super::*;

#[test]
fn windows_cmd_shell_invocation_matches_cmd_d_s_c_and_keeps_direct_argv_untouched() {
    let quoted = r#""C:\Program Files\Tools\status.exe" --short"#;
    let args: Vec<String> = ["/d", "/s", "/c", quoted].into_iter().map(str::to_string).collect();
    let matched = windows_cmd_shell_invocation(r"C:\Windows\System32\cmd.exe", &args);
    assert_eq!(matched, Some((&args[..3], quoted)));

    // Direct argv invocations must never take the cmd raw-arg path.
    let direct_args = vec!["--short".to_string()];
    assert_eq!(windows_cmd_shell_invocation(r"C:\Program Files\Tools\status.exe", &direct_args), None);

    // Plain `/c` without `/s` keeps standard argv handling.
    let no_s: Vec<String> = ["/c", quoted].into_iter().map(str::to_string).collect();
    assert_eq!(windows_cmd_shell_invocation("cmd.exe", &no_s), None);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_cmd_shell_executes_quoted_path_with_spaces_real_child() {
    let dir = tempfile::tempdir().unwrap();
    let spaced_dir = dir.path().join("Program Tools");
    std::fs::create_dir_all(&spaced_dir).unwrap();
    let script = spaced_dir.join("status tool.cmd");
    std::fs::write(&script, "@echo off\r\necho OK %*\r\nexit /b 0\r\n").unwrap();

    let comspec = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
    let cmd_str = format!("\"{}\" --short", script.display());
    let args = vec!["/d".into(), "/s".into(), "/c".into(), cmd_str];
    let mut cmd = build_with_prepared(
        &comspec,
        &args,
        dir.path().to_str().unwrap(),
        &[],
        false,
        &super::super::super::subenv::EnvPolicy::default(),
        false,
        None,
    )
    .unwrap();
    // `build_with_prepared` isolates the child with `CREATE_SUSPENDED` on Windows, so it
    // must be spawned through `platform::spawn` to adopt it into its Job Object and resume it.
    let child = platform::spawn(&mut cmd).expect("spawn isolated cmd child");
    let out = tokio::time::timeout(std::time::Duration::from_secs(15), child.wait_with_output())
        .await
        .expect("cmd child timed out waiting to exit")
        .expect("wait_with_output failed");
    assert!(out.status.success(), "cmd failed: stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first_line = stdout.split('\n').next().unwrap_or("").trim_end_matches('\r');
    assert_eq!(first_line, "OK --short", "unexpected stdout: {stdout:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn run_sandboxed_output_sync_enforces_restrict_read() {
    if crate::ossandbox::backend() == crate::ossandbox::Backend::None {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let secret = outside.join("secret.txt");
    std::fs::write(&secret, "top-secret\n").unwrap();

    let lua = mlua::Lua::new();
    let policy_tbl = lua.create_table().unwrap();
    policy_tbl.set("level", "read-only").unwrap();
    policy_tbl.set("restrict_read", true).unwrap();
    let readable = lua.create_table().unwrap();
    readable.push(ws.to_string_lossy().as_ref()).unwrap();
    policy_tbl.set("readable", readable).unwrap();
    let policy = crate::ossandbox::Policy::from_lua(&lua, &mlua::Value::Table(policy_tbl), &ws).unwrap().unwrap();
    let prepared = Prepared::from_policy(policy, &ws).unwrap();

    let args = vec![secret.to_string_lossy().into_owned()];
    let owner = crate::trees::Owner::of(&lua);
    crate::trees::clear_recorded_pids_for_test();
    let sandboxed = run_sandboxed_output_sync("cat", &args, &ws, &[], Some(&prepared), Some(owner.clone())).unwrap();
    assert!(
        !sandboxed.status.success(),
        "sandboxed command must not read outside readable roots: stdout={}",
        String::from_utf8_lossy(&sandboxed.stdout)
    );
    let unsandboxed = run_sandboxed_output_sync("cat", &args, &ws, &[], None, Some(owner.clone())).unwrap();
    assert!(unsandboxed.status.success());
    assert_eq!(String::from_utf8_lossy(&unsandboxed.stdout), "top-secret\n");
    let pids = crate::trees::take_recorded_pids_for_test();
    assert!(!pids.is_empty(), "expected child PIDs to be recorded");
    let live = crate::trees::live_snapshot();
    for pid in &pids {
        assert!(!live.contains(pid), "LIVE must release completed short command pid {pid}");
    }
    assert!(owner.is_empty(), "Owner must release completed short commands");
}

#[cfg(unix)]
#[tokio::test]
async fn run_sandboxed_output_sync_cleans_up_tree_registry_across_consecutive_commands() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    let lua = mlua::Lua::new();
    let owner = crate::trees::Owner::of(&lua);

    for i in 0..4 {
        let script = if i % 2 == 0 { "echo ok" } else { "exit 7" };
        let args = vec!["-c".to_string(), script.to_string()];
        crate::trees::clear_recorded_pids_for_test();
        let out = run_sandboxed_output_sync("sh", &args, ws, &[], None, Some(owner.clone())).unwrap();
        assert_eq!(out.status.success(), i % 2 == 0);
        let pids = crate::trees::take_recorded_pids_for_test();
        assert!(!pids.is_empty(), "expected child PID to be recorded for short command #{i}");
        let live = crate::trees::live_snapshot();
        for pid in &pids {
            assert!(!live.contains(pid), "LIVE must release pid {pid} after short command #{i}");
        }
        assert!(owner.is_empty(), "Owner must release pid after short command #{i}");
    }

    crate::trees::clear_recorded_pids_for_test();
    let err = run_sandboxed_output_sync("/nonexistent/mare-missing-bin", &[], ws, &[], None, Some(owner.clone()));
    assert!(err.is_err());
    let pids = crate::trees::take_recorded_pids_for_test();
    let live = crate::trees::live_snapshot();
    for pid in &pids {
        assert!(!live.contains(pid), "LIVE must release failed command pid {pid}");
    }
    assert!(owner.is_empty());
}

#[tokio::test]
async fn drain_pipe_tasks_shares_single_deadline_when_one_pipe_closes_early() {
    let (mut r1, w1) = tokio::io::duplex(64);
    let (mut r2, w2) = tokio::io::duplex(64);
    tokio::spawn(async move {
        // sleep-ok: hold pipe 1 open past half of 250ms drain deadline
        tokio::time::sleep(Duration::from_millis(160)).await;
        drop(w1);
    });

    let t1 = tokio::spawn(async move {
        let mut buf = [0u8; 16];
        while let Ok(n) = r1.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
    });
    let t2 = tokio::spawn(async move {
        let mut buf = [0u8; 16];
        while let Ok(n) = r2.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
    });

    let started = tokio::time::Instant::now();
    let timed_out = drain_pipe_tasks(Some(t1), Some(t2), IO_DRAIN_TIMEOUT).await;
    let elapsed = started.elapsed();
    drop(w2);

    assert!(timed_out, "open second pipe must trigger timeout");
    assert!(
        elapsed < Duration::from_millis(330),
        "drain_pipe_tasks must share a single 250ms deadline across stdout and stderr, took {elapsed:?}"
    );
}
