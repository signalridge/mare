use super::*;
use crate::ossandbox::{Backend, Policy};

#[test]
fn worker_initialization_failure_stops_child_before_returning() {
    if crate::ossandbox::backend() != Backend::Bwrap {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let lua = mlua::Lua::new();
    let spec = lua.create_table().unwrap();
    spec.set("level", "workspace-write").unwrap();
    spec.set("network", true).unwrap();
    let policy = Policy::from_lua(&lua, &mlua::Value::Table(spec), dir.path()).unwrap().unwrap();
    let prepared = Prepared::from_policy(policy, dir.path()).unwrap();
    let wrapped = prepared.wrap_monitored("sh", &["-c".into(), "sleep 1; touch continued".into()]);
    let s = Spec {
        cmd: "sh".into(),
        args: vec![],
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
    let restrict = pre_exec_restrict(&wrapped).unwrap();
    crate::trees::clear_recorded_pids_for_test();
    assert!(spawn_native(&s, &wrapped.prog, &wrapped.args, &wrapped.env, restrict, tx, Some(&prepared)).is_err());
    let pids = crate::trees::take_recorded_pids_for_test();
    assert!(!pids.is_empty(), "expected PTY child PID to be recorded before worker failure");
    let live = crate::trees::live_snapshot();
    for pid in &pids {
        assert!(!live.contains(pid), "failed PTY spawn must unregister pid {pid} from LIVE");
    }
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(!dir.path().join("continued").exists(), "child continued after an error return");
    for _ in 0..100 {
        if !dir.path().join(".mare").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!dir.path().join(".mare").exists());
}
