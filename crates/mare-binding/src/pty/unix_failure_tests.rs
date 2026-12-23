use super::*;

#[test]
fn failed_pty_worker_init_unregisters_from_live_trees() {
    let dir = tempfile::tempdir().unwrap();
    let s = Spec {
        cmd: "sh".into(),
        args: vec!["-c".into(), "sleep 30".into()],
        cwd: dir.path().to_string_lossy().into_owned(),
        env: vec![],
        clear_env: false,
        env_policy: Default::default(),
        cols: 80,
        rows: 24,
        buffer_bytes: 4 * 1024 * 1024,
        scrollback_lines: 10000,
        emulate: false,
    };
    let (tx, _, _) = output::channel();
    FAIL_PTY_WORKER.with(|flag| flag.set(true));
    crate::trees::clear_recorded_pids_for_test();
    assert!(spawn_native(&s, &s.cmd, &s.args, &s.env, None, tx, None).is_err());
    let pids = crate::trees::take_recorded_pids_for_test();
    assert!(!pids.is_empty(), "expected PTY child PID to be recorded before worker failure");
    let live = crate::trees::live_snapshot();
    for pid in &pids {
        assert!(!live.contains(pid), "failed PTY worker initialization must clean up LIVE entry for pid {pid}");
    }
}
