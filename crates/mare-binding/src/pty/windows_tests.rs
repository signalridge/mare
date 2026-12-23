use super::*;

/// A ConPTY child is in its own Job Object (only job members count for `tree_alive` on
/// Windows), and killing the terminal ends the tree: `ping` under `cmd` goes too.
#[test]
fn conpty_children_are_in_a_job_and_die_with_it() {
    let lua = Lua::new();
    let s = Spec {
        cmd: "cmd".into(),
        args: vec!["/c".into(), "ping -n 30 127.0.0.1 >NUL".into()],
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        env: vec![],
        clear_env: false,
        env_policy: Default::default(),
        cols: 80,
        rows: 24,
        buffer_bytes: 4 * 1024 * 1024,
        scrollback_lines: 10000,
        emulate: false,
    };
    let (tx, rx, closed) = output::channel();
    let inner = spawn_native(&s, &s.cmd, &s.args, &[], None, tx, None).expect("spawn");
    let tree_id = match &inner {
        Inner::Native(native) => Some(native.term().lock().unwrap().tree_identity()),
        Inner::Bridged { .. } => None,
    };
    let pty = Pty {
        inner,
        rx: AsyncMutex::new(rx),
        _sandbox: None,
        _tree: Some(crate::trees::Tree::new(None, None)),
        tree_id,
        lease: lease::Lease::prepare(&lua).unwrap(),
        filter: Mutex::new(mare_shared::ansi::StreamFilter::new(false)),
        view: Mutex::new(view::View::new(24, 80).unwrap()),
        view_enabled: false,
        closed,
    };
    let pid = pty.pid();
    assert!(platform::tree_alive(pid), "the ConPTY child must be inside a Job Object");
    pty.kill().expect("kill");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while platform::tree_alive(pid) && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!platform::tree_alive(pid), "the job (cmd + ping) outlived the kill");
}
