//! Detachable sessions P5: launcher `-c`/`-r` reattach, peer registry fields, `/resume`
//! background marks, and lock-prompt attach hints.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common::*;

const READY: &str = "Ask mare anything";
const COLS: u16 = 100;
const ROWS: u16 = 30;

struct Detachable {
    home: tempfile::TempDir,
}

impl Detachable {
    fn new(test: &str) -> Option<Self> {
        let backend = mare_binding::ossandbox::backend().name();
        mare_binding::ossandbox::expect::require(test, backend, &["bwrap", "seatbelt"])
            .then(|| Self { home: tempfile::tempdir().unwrap() })
    }

    fn path(&self) -> &Path {
        self.home.path()
    }

    fn cmd(&self) -> MareCmd {
        MareCmd::new().home_dir(self.path())
    }

    fn sockets(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.path().join("state/attach"))
            .map(|entries| entries.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default()
    }

    fn worker(&self) -> u32 {
        let sockets = self.sockets();
        assert_eq!(sockets.len(), 1, "one attach socket: {sockets:?}");
        sockets[0].file_stem().unwrap().to_str().unwrap().parse().unwrap()
    }

    fn peer_entry(&self, pid: u32) -> Option<Value> {
        let p = self.path().join(format!("state/peers/{pid}.json"));
        std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok())
    }

    /// Run `mare` directly in a shell without `MareCmd::pty` appending `--set`.
    fn run_raw_in_dir(&self, cwd: &Path, args: &[&str]) -> MareCmd {
        let mare = mare_pty_program(&mut Vec::new()).to_string();
        let mut sh = vec!["-c".into(), "cd \"$1\" && shift 2 && exec \"$0\" \"$@\"".into(), mare];
        sh.push(cwd.to_string_lossy().into_owned());
        sh.push("--".into());
        sh.extend(args.iter().map(|a| a.to_string()));
        self.cmd().no_init().shell_wrap("sh", sh)
    }

    fn run_non_tty(&self, cwd: &Path, args: &[&str]) -> std::process::Output {
        let mare = mare_pty_program(&mut Vec::new()).to_string();
        let tmp = self.path().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        std::process::Command::new(mare)
            .args(args)
            .current_dir(cwd)
            .env("MARE_HOME", self.path())
            .env("TMPDIR", &tmp)
            .env("TMP", &tmp)
            .env("TEMP", &tmp)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap()
    }
}

impl Drop for Detachable {
    fn drop(&mut self) {
        for socket in self.sockets() {
            let pid = socket.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse().ok());
            mare_binding::platform::signal_tree(pid, mare_binding::platform::Signal::Kill);
        }
    }
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(WAIT_SECS);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        // sleep-ok: polls a file or process state that has no event
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn write_init(home: &Path, body: &str) {
    let cfg = home.join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("init.lua"), body).unwrap();
}

/// `mare -c` and `mare -r <prefix|name>` attach directly before `init.lua` loads (even in an
/// untrusted folder), and the peer registry tracks `session_id` and `detachable.attached` without
/// exposing the attach socket path.
#[test]
fn pty_continue_and_resume_attach_live_worker_and_peer_registry_tracks_state() {
    let Some(d) = Detachable::new("pty_continue_and_resume_attach_live_worker_and_peer_registry_tracks_state") else {
        return;
    };
    let work = tempfile::tempdir().unwrap();
    let proj_mare = work.path().join(".mare");
    std::fs::create_dir_all(&proj_mare).unwrap();
    let proj_marker = work.path().join("project-ran");
    std::fs::write(
        proj_mare.join("init.lua"),
        format!("local f = assert(io.open({proj_marker:?}, \"w\"))\nf:write(\"ran\")\nf:close()\n"),
    )
    .unwrap();
    let script = json!([{ "text": "BG_FIRST_REPLY" }]);
    let script_lit = serde_json::to_string(&script.to_string()).unwrap();
    write_init(
        d.path(),
        &format!(
            "mare.setup {{ model = \"faux/echo\", plugins = {{ onboarding = {{ plugins = false }}, [\"provider-faux\"] = {{ script_json = {script_lit} }} }} }}\n"
        ),
    );
    let peer_name = "my 'bg'";
    let mut first = d
        .run_raw_in_dir(
            work.path(),
            &["--no-trust", "--set", "detachable=true", "--set", &format!("peer.name={peer_name}")],
        )
        .no_term_probe()
        .pty(COLS, ROWS);
    first.wait_screen("ready", |s| s.contains(READY));
    first.prompt_screen("hello bg", "first reply", |s| s.contains("BG_FIRST_REPLY") && s.contains(READY));
    let worker = d.worker();

    // While attached, peer registry records session_id and detachable.attached = true.
    wait_until("peer registry shows attached and session_id", || {
        d.peer_entry(worker).is_some_and(|e| {
            e.get("session_id").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
                && e.pointer("/detachable/attached") == Some(&json!(true))
        })
    });
    let entry = d.peer_entry(worker).unwrap();
    let sid = entry["session_id"].as_str().unwrap().to_string();
    let raw_entry = serde_json::to_string(&entry).unwrap();
    assert!(!raw_entry.contains("state/attach"), "attach socket path leaked into peer registry: {raw_entry}");
    let prefix = &sid[..sid.len().min(8)];

    // Detach via Ctrl+Z -> peer registry updates detachable.attached = false.
    first.send(b"\x1a");
    assert_eq!(first.wait_exit_code(15), Some(0));
    wait_until("peer registry shows detached", || {
        d.peer_entry(worker).is_some_and(|e| e.pointer("/detachable/attached") == Some(&json!(false)))
    });

    // `mare -c` in the untrusted folder attaches directly without running project init.lua.
    let mut cont = d.run_raw_in_dir(work.path(), &["-c"]).no_term_probe().pty(COLS, ROWS);
    cont.wait_screen("attached transcript", |s| s.contains("BG_FIRST_REPLY"));
    assert!(cont.text().contains(&format!("attaching to {peer_name}")), "{:?}", cont.text());
    assert!(!proj_marker.exists(), "attaching must not run untrusted project init.lua");
    wait_until("peer registry shows reattached", || {
        d.peer_entry(worker).is_some_and(|e| e.pointer("/detachable/attached") == Some(&json!(true)))
    });
    cont.send(b"\x1a");
    assert_eq!(cont.wait_exit_code(15), Some(0));

    // `mare -r <id-prefix>` from another directory attaches directly.
    let other = tempfile::tempdir().unwrap();
    let mut by_prefix = d.run_raw_in_dir(other.path(), &["-r", prefix]).no_term_probe().pty(COLS, ROWS);
    by_prefix.wait_screen("attached by prefix", |s| s.contains("BG_FIRST_REPLY"));

    // `mare -r <name>` takes over from the attached terminal.
    let mut by_name = d.run_raw_in_dir(other.path(), &["-r", peer_name]).no_term_probe().pty(COLS, ROWS);
    assert_eq!(by_prefix.wait_exit_code(15), Some(0));
    assert!(by_prefix.text().contains("attached from another terminal"), "{:?}", by_prefix.text());
    by_name.wait_screen("attached by name", |s| s.contains("BG_FIRST_REPLY"));

    // Clean exit.
    by_name.send(b"\x04");
    assert_eq!(by_name.wait_exit_code(15), Some(0));
    wait_until("worker exited", || !pid_alive(worker));
}

/// `-c` and `-r` skip auto-attach for prompt arguments, unapplicable flags, non-TTY, `-p`,
/// `--fork-session`, another cwd, multiple detached workers, hung sockets, and when a newer
/// saved TUI session exists on disk.
#[test]
fn pty_continue_and_resume_skip_attach_for_exclusions_and_newer_session() {
    let Some(d) = Detachable::new("pty_continue_and_resume_skip_attach_for_exclusions_and_newer_session") else {
        return;
    };
    let work_a = tempfile::tempdir().unwrap();
    let work_b = tempfile::tempdir().unwrap();
    let script = json!([{ "text": "WORKER_ONE" }]);
    let script_lit = serde_json::to_string(&script.to_string()).unwrap();
    write_init(
        d.path(),
        &format!(
            "mare.setup {{ model = \"faux/echo\", plugins = {{ onboarding = {{ plugins = false }}, [\"provider-faux\"] = {{ script_json = {script_lit} }} }} }}\n"
        ),
    );

    let mut w1 = d
        .run_raw_in_dir(work_a.path(), &["--set", "detachable=true", "--set", "peer.name=w1"])
        .no_term_probe()
        .pty(COLS, ROWS);
    w1.wait_screen("w1 ready", |s| s.contains(READY));
    w1.prompt_screen("first", "w1 reply", |s| s.contains("WORKER_ONE") && s.contains(READY));
    let w1_pid = d.worker();
    w1.send(b"\x1a");
    assert_eq!(w1.wait_exit_code(15), Some(0));

    // Non-TTY stdout and `-p` must not attach (and must not hang).
    let non_tty = d.run_non_tty(work_a.path(), &["-c"]);
    assert!(!String::from_utf8_lossy(&non_tty.stderr).contains("attaching to"));
    let headless = d.run_non_tty(work_a.path(), &["-c", "-p", "hi"]);
    assert!(!String::from_utf8_lossy(&headless.stderr).contains("attaching to"));

    // `--model` and prompt must NOT attach and must report plainly that they were not applied.
    let mut with_model =
        d.run_raw_in_dir(work_a.path(), &["-c", "--model", "faux/other"]).no_term_probe().pty(COLS, ROWS);
    with_model.wait_text("not applied model", |s| {
        s.contains("not attaching to background session w1") && s.contains("--model")
    });
    with_model.hang_up();
    with_model.wait_exit(15);

    let mut with_prompt = d.run_raw_in_dir(work_a.path(), &["-c", "my prompt"]).no_term_probe().pty(COLS, ROWS);
    with_prompt.wait_text("not applied prompt", |s| {
        s.contains("not attaching to background session w1") && s.contains("prompt")
    });
    with_prompt.hang_up();
    with_prompt.wait_exit(15);

    // `--fork-session` must not attach.
    let mut forked = d.run_raw_in_dir(work_a.path(), &["-c", "--fork-session"]).no_term_probe().pty(COLS, ROWS);
    forked.wait_screen("forked session lock or prompt", |s| {
        s.contains(READY) || s.contains("running in the background") || s.contains("Fork into a new session")
    });
    assert!(!forked.text().contains("attaching to w1"), "{:?}", forked.text());
    forked.hang_up();
    forked.wait_exit(15);

    // Different directory (`work_b`) must never attach to `work_a`'s worker.
    let mut wrong_cwd = d.run_raw_in_dir(work_b.path(), &["-c"]).no_term_probe().pty(COLS, ROWS);
    wrong_cwd.wait_screen("wrong cwd starts fresh", |s| s.contains(READY) && !s.contains("WORKER_ONE"));
    assert!(!wrong_cwd.text().contains("attaching to w1"));
    wrong_cwd.send(b"\x04");
    assert_eq!(wrong_cwd.wait_exit_code(15), Some(0));

    // A hung socket in `state/attach/` must time out cleanly without hanging `mare -c`.
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let hung_sock = d.path().join("state/attach/999999.sock");
    std::fs::create_dir_all(hung_sock.parent().unwrap()).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&hung_sock).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hung_sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    let _remove_hung = RemoveOnDrop(hung_sock.clone());
    let _accept = std::thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept() {
            held.push(stream);
        }
    });
    let t0 = Instant::now();
    let mut past_hung = d.run_raw_in_dir(work_a.path(), &["-c"]).no_term_probe().pty(COLS, ROWS);
    past_hung.wait_screen("attached w1 despite hung socket", |s| s.contains("WORKER_ONE"));
    assert!(t0.elapsed() < Duration::from_secs(12), "hung socket stalled -c for {:?}", t0.elapsed());
    let hung_text = past_hung.text();
    assert!(hung_text.contains("background session 999999 did not answer"), "hung warning: {hung_text:?}");
    assert!(
        !hung_text.contains("Resource temporarily unavailable") && !hung_text.contains("os error 11"),
        "raw OS timeout error leaked: {hung_text:?}"
    );
    past_hung.send(b"\x1a");
    assert_eq!(past_hung.wait_exit_code(15), Some(0));
    drop(_remove_hung);

    // Two detached workers in `work_a`: `-c` names both and does not attach.
    let mut w2 = d
        .run_raw_in_dir(work_a.path(), &["--set", "detachable=true", "--set", "peer.name=w2"])
        .no_term_probe()
        .pty(COLS, ROWS);
    w2.wait_screen("w2 ready", |s| s.contains(READY));
    w2.prompt_screen("second", "w2 reply", |s| s.contains("WORKER_ONE") && s.contains(READY));
    w2.send(b"\x1a");
    assert_eq!(w2.wait_exit_code(15), Some(0));

    let mut both = d.run_raw_in_dir(work_a.path(), &["-c"]).no_term_probe().pty(COLS, ROWS);
    both.wait_text("multiple detached named", |s| {
        s.contains("multiple detached sessions") && s.contains("w1") && s.contains("w2")
    });
    both.hang_up();
    both.wait_exit(15);

    // Clean up w2 so only w1 remains, then save a newer non-detached session `s2` on disk.
    let _ = d.run_non_tty(work_a.path(), &["bg", "stop", "w2"]);
    wait_until("w2 stopped", || {
        d.run_non_tty(work_a.path(), &["bg", "list", "--json"]).stdout.windows(4).all(|w| w != b"\"w2\"")
    });
    let mut newer = d.run_raw_in_dir(work_a.path(), &[]).no_term_probe().pty(COLS, ROWS);
    newer.wait_screen("newer ready", |s| s.contains(READY));
    newer.prompt_screen("newer session", "newer reply", |s| s.contains("WORKER_ONE") && s.contains(READY));
    newer.send(b"\x04");
    assert_eq!(newer.wait_exit_code(15), Some(0));

    // Now `mare -c` must open `newer session` (NOT attach to `w1`).
    let mut opened_newer = d.run_raw_in_dir(work_a.path(), &["-c"]).no_term_probe().pty(COLS, ROWS);
    opened_newer.wait_screen("opened newer session", |s| s.contains("newer session"));
    assert!(!opened_newer.text().contains("attaching to w1"), "{:?}", opened_newer.text());
    opened_newer.send(b"\x04");
    assert_eq!(opened_newer.wait_exit_code(15), Some(0));

    assert!(pid_alive(w1_pid));
    let _ = d.run_non_tty(work_a.path(), &["bg", "stop", "w1"]);
}

/// `/resume` marks sessions held by a detachable worker as `background`, and selecting one shows
/// the lock prompt with the exact shell-quoted `mare bg attach` command (no nested attach).
#[test]
fn pty_resume_picker_marks_background_and_lock_prompt_names_quoted_command() {
    let Some(d) = Detachable::new("pty_resume_picker_marks_background_and_lock_prompt_names_quoted_command") else {
        return;
    };
    let work = tempfile::tempdir().unwrap();
    let script = json!([{ "text": "BG_MARK_REPLY" }]);
    let script_lit = serde_json::to_string(&script.to_string()).unwrap();
    write_init(
        d.path(),
        &format!(
            "mare.setup {{ model = \"faux/echo\", plugins = {{ onboarding = {{ plugins = false }}, [\"provider-faux\"] = {{ script_json = {script_lit} }} }} }}\n"
        ),
    );
    let peer_name = "bg 'demo'";
    let expected_cmd = "mare bg attach 'bg '\\''demo'\\'''";
    let mut bg = d
        .run_raw_in_dir(work.path(), &["--set", "detachable=true", "--set", &format!("peer.name={peer_name}")])
        .no_term_probe()
        .pty(COLS, ROWS);
    bg.wait_screen("bg ready", |s| s.contains(READY));
    bg.prompt_screen("bg mark session", "bg reply", |s| s.contains("BG_MARK_REPLY") && s.contains(READY));
    let worker = d.worker();
    wait_until("peer registry shows attached", || {
        d.peer_entry(worker).is_some_and(|e| e.pointer("/detachable/attached") == Some(&json!(true)))
    });

    // While attached in another terminal, `/resume` keeps `open in <name>` and the lock prompt
    // says it is open in another terminal and that `mare bg attach` takes it over.
    let mut att_viewer = d.run_raw_in_dir(work.path(), &[]).no_term_probe().pty(COLS, ROWS);
    att_viewer.wait_screen("att viewer ready", |s| s.contains(READY));
    att_viewer.send(b"/resume");
    att_viewer.wait_screen("att resume popup", |s| s.contains("› /resume"));
    att_viewer.send(b"\r");
    att_viewer.wait_screen("picker shows open in mark when attached", |s| {
        s.contains(&format!("open in {peer_name}")) && !s.contains("background")
    });
    att_viewer.send(b"\r");
    att_viewer.wait_screen("lock prompt shows takeover hint when attached", |s| {
        let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
        joined.contains("open in another terminal")
            && joined.contains(expected_cmd)
            && joined.contains("takes it over")
            && !joined.contains("running in the background")
    });
    att_viewer.send(b"\x1b");
    att_viewer.wait_screen("att dismissed", |s| !s.contains("open in another terminal"));
    att_viewer.send(b"\x04");
    assert_eq!(att_viewer.wait_exit_code(15), Some(0));

    bg.send(b"\x1a");
    assert_eq!(bg.wait_exit_code(15), Some(0));
    wait_until("peer registry shows detached", || {
        d.peer_entry(worker).is_some_and(|e| e.pointer("/detachable/attached") == Some(&json!(false)))
    });

    // Open a normal session in the same directory and inspect `/resume`.
    let mut viewer = d.run_raw_in_dir(work.path(), &[]).no_term_probe().pty(COLS, ROWS);
    viewer.wait_screen("viewer ready", |s| s.contains(READY));
    viewer.send(b"/resume");
    viewer.wait_screen("resume popup", |s| s.contains("› /resume"));
    viewer.send(b"\r");
    viewer.wait_screen("picker shows background mark", |s| s.contains("background") && s.contains(peer_name));
    // Press Enter on the highlighted background session -> lock prompt with exact quoted command.
    viewer.send(b"\r");
    viewer.wait_screen("lock prompt shows quoted attach command", |s| {
        let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
        joined.contains("running in the background")
            && joined.contains(expected_cmd)
            && joined.contains("View read-only")
            && !joined.contains("Attach here")
    });
    viewer.send(b"\x1b");
    viewer.wait_screen("dismissed", |s| !s.contains("running in the background"));
    viewer.send(b"\x04");
    assert_eq!(viewer.wait_exit_code(15), Some(0));

    // Confirm the exact quoted command from the hint attaches when pasted into a shell.
    let mare = mare_pty_program(&mut Vec::new()).to_string();
    let pasted_script = "PATH=\"$(dirname \"$1\"):$PATH\" exec sh -c \"$2\"".to_string();
    let mut pasted = d
        .cmd()
        .no_init()
        .shell_wrap("sh", vec!["-c".into(), pasted_script, "sh".into(), mare, expected_cmd.into()])
        .no_term_probe()
        .pty(COLS, ROWS);
    pasted.wait_screen("pasted command attached", |s| s.contains("BG_MARK_REPLY"));
    pasted.send(b"\x04");
    assert_eq!(pasted.wait_exit_code(15), Some(0));
    wait_until("worker exited", || !pid_alive(worker));
}

/// Under `zh-CN`, the `/resume` picker and lock prompt show the translated `后台` mark and hint.
#[test]
fn pty_resume_picker_and_lock_prompt_are_translated_in_zh_cn() {
    let Some(d) = Detachable::new("pty_resume_picker_and_lock_prompt_are_translated_in_zh_cn") else { return };
    let work = tempfile::tempdir().unwrap();
    let script = json!([{ "text": "ZH_BG_REPLY" }]);
    let script_lit = serde_json::to_string(&script.to_string()).unwrap();
    write_init(
        d.path(),
        &format!(
            "mare.setup {{ locale = \"zh-CN\", model = \"faux/echo\", plugins = {{ onboarding = {{ plugins = false }}, [\"provider-faux\"] = {{ script_json = {script_lit} }} }} }}\n"
        ),
    );
    let mut bg = d
        .run_raw_in_dir(work.path(), &["--set", "detachable=true", "--set", "peer.name=zh-demo"])
        .env("MARE_LOCALE", "zh-CN")
        .no_term_probe()
        .pty(COLS, ROWS);
    bg.wait_screen("bg ready", |s| s.contains("向 mare 提问"));
    bg.prompt_screen("test session", "bg reply", |s| s.contains("ZH_BG_REPLY"));
    let worker = d.worker();
    bg.send(b"\x1a");
    assert_eq!(bg.wait_exit_code(15), Some(0));
    wait_until("peer registry shows detached", || {
        d.peer_entry(worker).is_some_and(|e| e.pointer("/detachable/attached") == Some(&json!(false)))
    });

    let mut viewer = d.run_raw_in_dir(work.path(), &[]).env("MARE_LOCALE", "zh-CN").no_term_probe().pty(COLS, ROWS);
    viewer.wait_screen("viewer ready", |s| s.contains("向 mare 提问"));
    viewer.send(b"/resume");
    viewer.wait_screen("resume popup", |s| s.contains("› /resume"));
    viewer.send(b"\r");
    viewer.wait_screen("picker shows zh background mark", |s| s.contains("后台") && s.contains("zh-demo"));
    viewer.send(b"\r");
    viewer.wait_screen("lock prompt shows zh background hint", |s| {
        s.contains("正在后台运行") && s.contains("mare bg attach zh-demo")
    });
    viewer.send(b"\x1b");
    viewer.wait_screen("dismissed", |s| !s.contains("正在后台运行"));
    viewer.send(b"\x04");
    assert_eq!(viewer.wait_exit_code(15), Some(0));
    let _ = d.run_non_tty(work.path(), &["bg", "stop", "zh-demo"]);
}
