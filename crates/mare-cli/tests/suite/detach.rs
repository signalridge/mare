//! Detachable sessions, floor layer: the real `mare` binary in a pseudo-terminal starts a worker
//! that outlives the terminal, and `mare bg attach` shows it in another one.
#![cfg(unix)]

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::tui_pty::walk;
use crate::common::*;

const READY: &str = "Ask mare anything";
const COLS: u16 = 100;
const ROWS: u16 = 30;

/// One detachable session: what its terminals share. Ends the worker with the test.
struct Detachable {
    home: tempfile::TempDir,
}

impl Detachable {
    /// `None`: no sandbox backend here can hide the attach socket, so nothing is detachable.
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

    fn start(&self, script: Value) -> MareCmd {
        self.cmd().faux(script).env("MARE_DETACHABLE", "1")
    }

    fn sockets(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.path().join("state/attach"))
            .map(|entries| entries.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default()
    }

    /// The worker's pid: the name of its socket.
    fn worker(&self) -> u32 {
        let sockets = self.sockets();
        assert_eq!(sockets.len(), 1, "one attach socket: {sockets:?}");
        sockets[0].file_stem().unwrap().to_str().unwrap().parse().unwrap()
    }

    /// `mare bg attach` in another terminal.
    fn attach(&self) -> MareCmd {
        let pid = self.worker().to_string();
        self.cmd().no_init().args(["--set", "plugins.onboarding.plugins=false", "bg", "attach", &pid])
    }

    /// Run a non-interactive `mare bg …` subcommand against this test's `MARE_HOME`.
    fn run_bg(&self, args: &[&str]) -> std::process::Output {
        let mare = mare_pty_program(&mut Vec::new()).to_string();
        let tmp = self.path().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        std::process::Command::new(mare)
            .args(args)
            .env("MARE_HOME", self.path())
            .env("TMPDIR", &tmp)
            .env("TMP", &tmp)
            .env("TEMP", &tmp)
            .stdin(std::process::Stdio::null())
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

/// Run `mare` from a shell that writes `stty -a` and mare's exit code to `after`.
fn record_after(cmd: MareCmd, args: &[&str], after: &Path) -> MareCmd {
    let mare = mare_pty_program(&mut Vec::new()).to_string();
    let mut sh = vec![
        "-c".into(),
        "out=$1; shift; \"$0\" --set plugins.onboarding.plugins=false \"$@\"; echo \"code=$?\" > \"$out\"; stty -a >> \"$out\"; echo end >> \"$out\""
            .into(),
        mare,
        after.to_string_lossy().into_owned(),
    ];
    sh.extend(args.iter().map(|a| a.to_string()));
    cmd.shell_wrap("sh", sh)
}

/// The terminal `p` is usable again after mare, which exited with `code`.
fn assert_restored(p: &PtySession, after: &Path, code: i32) {
    wait_until("the shell to record the terminal", || {
        std::fs::read_to_string(after).is_ok_and(|s| s.trim_end().ends_with("end"))
    });
    let stty = std::fs::read_to_string(after).unwrap();
    assert!(stty.starts_with(&format!("code={code}\n")), "{stty}");
    let flags: Vec<&str> = stty.split_whitespace().collect();
    assert!(flags.contains(&"icanon") && flags.contains(&"echo"), "tty left in raw mode: {stty}");
    let out = p.text();
    for (on, off) in [("\x1b[?2004h", "\x1b[?2004l"), ("\x1b[>5u", "\x1b[<1u")] {
        let on = out.rfind(on).unwrap_or_else(|| panic!("{on:?} was never turned on"));
        assert!(out.rfind(off).is_some_and(|off| off > on), "{off:?} is missing: {:?}", tail(&out, 800));
    }
}

/// Answer the capability query as often as it is asked.
fn answer_probes(reply: &'static [u8]) -> impl FnMut(&[u8]) -> Option<Vec<u8>> + Send + 'static {
    let mut answered = 0;
    move |out| {
        let asked = out.windows(3).filter(|w| w == b"\x1b[c").count();
        (std::mem::replace(&mut answered, asked) < asked).then(|| reply.to_vec())
    }
}

/// The contract of a detachable session: the terminal goes away in the middle of a turn, the turn
/// goes on, and another terminal shows all of it.
#[test]
fn pty_a_detachable_session_survives_a_hangup_in_the_middle_of_a_turn() {
    let Some(d) = Detachable::new("pty_a_detachable_session_survives_a_hangup_in_the_middle_of_a_turn") else {
        return;
    };
    let go = d.path().join("go");
    let command = format!(
        "echo TOOL_RUNS_$MARE_DETACHED_PID; until [ -e '{}' ]; do sleep 0.1; done; echo TOOL_ENDED",
        go.display()
    );
    let mut first = d
        .start(json!([
            { "text": "EARLIER_ANSWER" },
            { "tool_calls": [{ "name": "bash", "arguments": { "command": command, "description": "wait" } }] },
            { "text": "TURN_COMPLETED" }
        ]))
        .setup("plugins = { permissions = { preset = \"full-access\", untrusted_preset = \"full-access\" } }")
        .no_term_probe()
        .pty(COLS, ROWS);
    first.wait_screen("the input box", |s| s.contains(READY));
    first.prompt_screen("a first question", "the first answer", |s| s.contains("EARLIER_ANSWER"));
    first.prompt_screen("do the slow thing", "the running tool", |s| s.contains("TOOL_RUNS"));
    let worker = d.worker();
    // `mare bg attach` in a tool needs to know which session it runs in
    first.wait_screen("the session's pid in the tool", |s| s.contains(&format!("TOOL_RUNS_{worker}")));
    first.hang_up();
    first.wait_exit(15);
    assert!(pid_alive(worker), "the session ended with its terminal");

    let mut second = d.attach().no_term_probe().pty(COLS, ROWS);
    second.wait_screen("the transcript in the new terminal", |s| {
        s.contains("EARLIER_ANSWER") && s.contains("do the slow thing") && s.contains("TOOL_RUNS")
    });
    std::fs::write(&go, "").unwrap();
    second.wait_screen("the turn to complete", |s| s.contains("TURN_COMPLETED") && s.contains(READY));
    let session = walk(&d.path().join("state/sessions"))
        .into_iter()
        .filter_map(|f| std::fs::read_to_string(f).ok())
        .any(|s| s.contains("do the slow thing") && s.contains("TOOL_ENDED"));
    assert!(session, "the turn is in the session file");

    second.send(b"\x04");
    assert_eq!(second.wait_exit_code(15), Some(0));
    wait_until("the worker to exit", || !pid_alive(worker));
    assert!(d.sockets().is_empty(), "the attach socket is removed on exit: {:?}", d.sockets());
}

/// Port of dim's `tui_same_instance_reconnect_restores_live_approval`: a question that was open
/// when the terminal went away is there, and can be answered, in the next one.
#[test]
fn pty_an_open_approval_is_answered_from_another_terminal() {
    let Some(d) = Detachable::new("pty_an_open_approval_is_answered_from_another_terminal") else { return };
    let mut first = d
        .start(json!([
            { "text": "FIRST_ANSWER" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "ok.txt", "content": "WRITTEN" } }] },
            { "text": "APPROVAL_DONE" }
        ]))
        .setup("plugins = { permissions = { enabled = true, preset = \"read-only\" } }")
        .no_term_probe()
        .pty(COLS, ROWS);
    first.wait_screen("the input box", |s| s.contains(READY));
    first.prompt_screen("hello", "the first answer", |s| s.contains("FIRST_ANSWER") && s.contains(READY));
    first.send(b"write ok.txt\r");
    first.wait_screen("the approval", |s| s.contains("Allow write?"));
    first.hang_up();
    first.wait_exit(15);

    let mut second = d.attach().no_term_probe().pty(COLS, ROWS);
    second.wait_screen("the open approval", |s| s.contains("Allow write?"));
    second.send(b"\r");
    second.wait_screen("the answer after the approved call", |s| s.contains("APPROVAL_DONE"));
    assert_eq!(std::fs::read_to_string(first.work_path().join("ok.txt")).unwrap(), "WRITTEN");
}

/// Port of dim's `a_daemon_keeps_no_descriptor_the_cli_inherited`: whoever waits for the launcher's
/// descriptors to close (an SSH connection, a script's pipe) is not kept by the worker.
#[test]
fn pty_the_worker_keeps_no_descriptor_the_launcher_inherited() {
    let Some(d) = Detachable::new("pty_the_worker_keeps_no_descriptor_the_launcher_inherited") else { return };
    let fifo = d.path().join("inherited");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let mut reader = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&fifo).unwrap();
    let mare = mare_pty_program(&mut Vec::new()).to_string();
    let script = "\"$0\" --set plugins.onboarding.plugins=false 7>\"$1\"";
    let mut p = d
        .start(json!([]))
        .no_term_probe()
        .shell_wrap("sh", vec!["-c".into(), script.into(), mare, fifo.to_string_lossy().into_owned()])
        .pty(COLS, ROWS);
    p.wait_screen("the input box", |s| s.contains(READY));
    let mut byte = [0u8; 1];
    let held = reader.read(&mut byte).unwrap_err();
    assert_eq!(held.kind(), std::io::ErrorKind::WouldBlock, "the launcher holds the descriptor");

    let worker = d.worker();
    p.hang_up();
    p.wait_exit(15);
    wait_until("the descriptor to close", || matches!((&reader).read(&mut [0u8; 1]), Ok(0)));
    assert!(pid_alive(worker));
}

/// Port of dim's `tui_stays_up_when_the_daemon_leaves_and_restores_the_terminal_on_exit`: however
/// the relay ends, its terminal is usable again, and a session's exit code is the command's.
#[test]
fn pty_the_terminal_is_restored_on_detach_and_on_exit() {
    let Some(d) = Detachable::new("pty_the_terminal_is_restored_on_detach_and_on_exit") else { return };
    const KITTY: &[u8] = b"\x1b[?1u\x1b[1;1R\x1b[?62;4c";
    let after = d.path().join("after-detach");
    let cmd = d.start(json!([])).init_tail("mare.keymap.set(\"editor\", \"<F8>\", \"suspend\")");
    let mut first = record_after(cmd, &[], &after).respond(answer_probes(KITTY)).pty(COLS, ROWS);
    first.wait_screen("the input box", |s| s.contains(READY));
    first.wait_text("the keyboard protocol", |s| s.contains("\x1b[>5u"));
    let worker = d.worker();
    first.send(b"\x1b[19~"); // F8
    assert_restored(&first, &after, 0);
    let hint = format!("mare bg attach {worker}");
    assert!(first.text().contains(&hint), "how to come back: {:?}", tail(&first.text(), 400));

    let after = d.path().join("after-exit");
    let pid = worker.to_string();
    let cmd = record_after(d.cmd().no_init(), &["bg", "attach", &pid], &after);
    let second = cmd.respond(answer_probes(KITTY)).pty(COLS, ROWS);
    second.wait_screen("the input box again", |s| s.contains(READY));
    second.wait_text("the keyboard protocol again", |s| s.contains("\x1b[>5u"));
    // SAFETY: a signal to the worker this test started.
    assert_eq!(unsafe { libc::kill(worker as libc::pid_t, libc::SIGTERM) }, 0);
    assert_restored(&second, &after, 0);

    let mut refused =
        d.start(json!([])).setup("no_such_option = 1").args(["--strict-config"]).no_term_probe().pty(COLS, ROWS);
    assert_eq!(refused.wait_exit_code(30), Some(2), "{:?}", tail(&refused.text(), 800));
    assert!(refused.text().contains("no_such_option"), "{:?}", tail(&refused.text(), 800));
}

/// When the worker is killed outright, the relay must report that the session is gone rather than
/// telling the user it keeps running, and still restore the terminal.
#[test]
fn pty_a_killed_session_is_reported_as_gone_and_restores_the_terminal() {
    let Some(d) = Detachable::new("pty_a_killed_session_is_reported_as_gone_and_restores_the_terminal") else { return };
    const KITTY: &[u8] = b"\x1b[?1u\x1b[1;1R\x1b[?62;4c";
    let after = d.path().join("after-kill");
    let p = record_after(d.start(json!([])), &[], &after).respond(answer_probes(KITTY)).pty(COLS, ROWS);
    p.wait_screen("the input box", |s| s.contains(READY));
    p.wait_text("the keyboard protocol", |s| s.contains("\x1b[>5u"));
    let worker = d.worker();
    // SAFETY: a signal to the worker this test started.
    assert_eq!(unsafe { libc::kill(worker as libc::pid_t, libc::SIGKILL) }, 0);
    assert_restored(&p, &after, 1);
    let out = p.text();
    assert!(
        out.contains("ended unexpectedly") && !out.contains("keeps running"),
        "relay misreported a killed session: {:?}",
        tail(&out, 400)
    );
}

/// A second attach takes over the terminal from the first, and a session refuses to attach inside
/// itself (its output would be its input).
#[test]
fn pty_a_second_attach_takes_over_and_self_attach_is_refused() {
    let Some(d) = Detachable::new("pty_a_second_attach_takes_over_and_self_attach_is_refused") else { return };
    let mut first = d.start(json!([])).no_term_probe().pty(COLS, ROWS);
    first.wait_screen("the input box", |s| s.contains(READY));
    let worker = d.worker();

    let mut inside = d.attach().env("MARE_DETACHED_PID", worker.to_string()).pty(COLS, ROWS);
    assert_eq!(inside.wait_exit_code(15), Some(2));
    assert!(inside.text().contains("cannot attach a session to itself"), "{:?}", inside.text());

    let mut second = d.attach().no_term_probe().pty(COLS, ROWS);
    assert_eq!(first.wait_exit_code(15), Some(0));
    assert!(first.text().contains("attached from another terminal"), "{:?}", tail(&first.text(), 400));
    second.wait_screen("the input box in the new terminal", |s| s.contains(READY));
    second.send(b"still here");
    second.wait_screen("the second terminal owns the session", |s| s.contains("still here"));
    assert!(pid_alive(worker));
}

/// `query` and attach answer on the attach thread even while a synchronous Lua callback blocks the
/// VM.
#[test]
fn pty_query_and_attach_answer_while_the_lua_vm_is_busy() {
    let Some(d) = Detachable::new("pty_query_and_attach_answer_while_the_lua_vm_is_busy") else { return };
    let busy = d.path().join("lua-busy");
    let release = d.path().join("lua-release");
    let plugin = format!(
        r#"return {{
  name = "busy-test",
  inject = {{ "commands" }},
  apply = function(ctx)
    ctx.commands:register("busy", {{
      local_only = true,
      run = function()
        local f = assert(io.open({busy:?}, "w"))
        f:write("busy")
        f:close()
        local deadline = os.time() + 10
        while os.time() < deadline do
          local r = io.open({release:?}, "r")
          if r then
            r:close()
            break
          end
        end
      end,
    }})
  end,
}}"#
    );
    let mut first = d
        .start(json!([]))
        .args(["--set", "watchdog_ms=20000"])
        .plugin("busy-test", &plugin)
        .no_term_probe()
        .pty(COLS, ROWS);
    first.wait_screen("the input box", |s| s.contains(READY));
    let worker = d.worker();
    first.send(b"/busy");
    first.wait_screen("the /busy popup", |s| s.contains("› /busy"));
    first.send(b"\r");
    let end = Instant::now() + Duration::from_secs(10);
    while !busy.exists() {
        assert!(
            Instant::now() < end,
            "timed out waiting for the Lua VM to enter the synchronous loop; screen:\n{}",
            first.screen()
        );
        // sleep-ok: polls marker file created by Lua command
        std::thread::sleep(Duration::from_millis(20));
    }

    // query answers without waiting for Lua
    let out = d.run_bg(&["bg", "list", "--json"]);
    assert!(out.status.success(), "bg list failed: {}", String::from_utf8_lossy(&out.stderr));
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    let arr = list.as_array().expect("JSON array");
    assert_eq!(arr.len(), 1, "{list}");
    assert_eq!(arr[0]["pid"], json!(worker));
    assert_eq!(arr[0]["attached"], json!(true));
    assert_eq!(arr[0]["version"], json!(env!("CARGO_PKG_VERSION")));

    // attach (takeover) answers without waiting for Lua
    let mut second = d.attach().no_term_probe().pty(COLS, ROWS);
    assert_eq!(first.wait_exit_code(15), Some(0));
    assert!(first.text().contains("attached from another terminal"), "{:?}", tail(&first.text(), 400));

    std::fs::write(&release, "").unwrap();
    second.wait_screen("the input box after releasing Lua", |s| s.contains(READY));
    second.send(b"after busy");
    second.wait_screen("input after busy loop", |s| s.contains("after busy"));
}

/// The default `Ctrl+Z` binding in a detachable session runs `detach`, leaves the worker running
/// (not stopped), and `mare bg list` / `mare bg attach` find it by name, id prefix, or omitted
/// target.
#[test]
fn pty_ctrl_z_detaches_and_list_shows_it_unattached() {
    let Some(d) = Detachable::new("pty_ctrl_z_detaches_and_list_shows_it_unattached") else { return };
    let mut first = d
        .start(json!([{ "text": "FIRST_ANSWER" }]))
        .args(["--set", "peer.name=work-demo"])
        .no_term_probe()
        .pty(COLS, ROWS);
    first.wait_screen("the input box", |s| s.contains(READY));
    first.prompt_screen("hello", "the first answer", |s| s.contains("FIRST_ANSWER") && s.contains(READY));
    first.send(b"draft kept");
    first.wait_screen("the draft", |s| s.contains("draft kept"));
    let worker = d.worker();

    // default Ctrl+Z binding (`keymap-default.lua` -> `detach` when `mare.ui.detachable()` is set)
    first.send(b"\x1a");
    assert_eq!(first.wait_exit_code(15), Some(0));
    let state = std::process::Command::new("ps").args(["-o", "stat=", "-p", &worker.to_string()]).output().unwrap();
    let state = String::from_utf8(state.stdout).unwrap();
    assert!(!state.trim().is_empty() && !state.contains('T'), "the worker is gone or stopped: {state:?}");

    // `mare bg list --json` wire shape
    let out = d.run_bg(&["bg", "list", "--json"]);
    assert!(out.status.success(), "bg list --json failed: {}", String::from_utf8_lossy(&out.stderr));
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    let arr = list.as_array().expect("JSON array");
    assert_eq!(arr.len(), 1, "{list}");
    let row = &arr[0];
    for key in ["name", "pid", "cwd", "session_id", "status", "attached", "started_at_ms", "version"] {
        assert!(row.get(key).is_some(), "missing key {key} in {row}");
    }
    assert_eq!(row["name"], json!("work-demo"));
    assert_eq!(row["pid"], json!(worker));
    assert_eq!(row["attached"], json!(false));
    assert!(row["started_at_ms"].as_u64().unwrap_or(0) > 0, "{row}");
    assert_eq!(row["version"], json!(env!("CARGO_PKG_VERSION")));
    let session_id = row["session_id"].as_str().expect("session_id present").to_string();
    let id_prefix = &session_id[..session_id.len().min(8)];
    let work_cwd = row["cwd"].as_str().expect("cwd present").to_string();

    // `mare bg` (no subcommand) prints the table
    let table = d.run_bg(&["bg"]);
    assert!(table.status.success());
    let stdout = String::from_utf8_lossy(&table.stdout);
    assert!(stdout.contains("NAME") && stdout.contains("work-demo") && stdout.contains("no"), "{stdout}");

    // attach with NO target from the worker's cwd
    let mare = mare_pty_program(&mut Vec::new()).to_string();
    let mut second = d
        .cmd()
        .no_init()
        .shell_wrap(
            "sh",
            vec![
                "-c".into(),
                "cd \"$1\" && exec \"$0\" --set plugins.onboarding.plugins=false bg attach".into(),
                mare,
                work_cwd,
            ],
        )
        .no_term_probe()
        .pty(COLS, ROWS);
    second.wait_screen("the draft after no-target attach", |s| s.contains("draft kept"));
    // Welcome now carries `name = "work-demo"`, so Ctrl+Z prints the name in the reattach hint.
    second.send(b"\x1a");
    assert_eq!(second.wait_exit_code(15), Some(0));
    assert!(second.text().contains("mare bg attach work-demo"), "{:?}", tail(&second.text(), 400));

    // attach by name
    let mut third = d
        .cmd()
        .no_init()
        .args(["--set", "plugins.onboarding.plugins=false", "bg", "attach", "work-demo"])
        .no_term_probe()
        .pty(COLS, ROWS);
    third.wait_screen("the draft after attach by name", |s| s.contains("draft kept"));
    third.send(b"\x1a");
    assert_eq!(third.wait_exit_code(15), Some(0));

    // attach by session id prefix
    let fourth = d
        .cmd()
        .no_init()
        .args(["--set", "plugins.onboarding.plugins=false", "bg", "attach", id_prefix])
        .no_term_probe()
        .pty(COLS, ROWS);
    fourth.wait_screen("the draft after attach by id prefix", |s| s.contains("draft kept"));
}

/// `mare bg stop` asks the worker for a graceful stop (running `app/shutdown`) and leaves the
/// session on disk.
#[test]
fn pty_bg_stop_runs_graceful_shutdown_and_keeps_the_session() {
    let Some(d) = Detachable::new("pty_bg_stop_runs_graceful_shutdown_and_keeps_the_session") else { return };
    let marker = d.path().join("shutdown-ran");
    let hook = format!(
        r#"mare.on("app/shutdown", function()
  local f = assert(io.open({marker:?}, "w"))
  f:write("ok")
  f:close()
end)"#
    );
    let mut first = d
        .start(json!([{ "text": "SAVED_ANSWER" }]))
        .args(["--set", "peer.name=stop-me"])
        .init_tail(&hook)
        .no_term_probe()
        .pty(COLS, ROWS);
    first.wait_screen("the input box", |s| s.contains(READY));
    first.prompt_screen("save this", "the saved answer", |s| s.contains("SAVED_ANSWER") && s.contains(READY));
    let worker = d.worker();
    first.hang_up();
    first.wait_exit(15);
    assert!(pid_alive(worker));

    let missing = d.run_bg(&["bg", "stop", "does-not-exist"]);
    assert_eq!(missing.status.code(), Some(2), "{}", String::from_utf8_lossy(&missing.stderr));

    let stopped = d.run_bg(&["bg", "stop", "stop-me"]);
    assert!(stopped.status.success(), "bg stop failed: {}", String::from_utf8_lossy(&stopped.stderr));
    wait_until("the worker to exit", || !pid_alive(worker));
    assert!(marker.exists(), "app/shutdown must run during `mare bg stop`");
    assert!(d.sockets().is_empty(), "attach socket must be removed on exit: {:?}", d.sockets());
    let session = walk(&d.path().join("state/sessions"))
        .into_iter()
        .filter_map(|f| std::fs::read_to_string(f).ok())
        .any(|s| s.contains("SAVED_ANSWER"));
    assert!(session, "the session must be on disk after `mare bg stop`");
}

/// A worker has no shell that could continue it, so a key the user bound to `suspend` releases the
/// terminal instead of stopping the process.
#[test]
fn pty_suspend_detaches_and_the_session_keeps_running() {
    let Some(d) = Detachable::new("pty_suspend_detaches_and_the_session_keeps_running") else { return };
    let mut first = d
        .start(json!([{ "text": "ANSWER_AFTER_SUSPEND" }]))
        .init_tail("mare.keymap.set(\"editor\", \"<F8>\", \"suspend\")")
        .no_term_probe()
        .pty(COLS, ROWS);
    first.wait_screen("the input box", |s| s.contains(READY));
    first.send(b"draft kept");
    first.wait_screen("the draft", |s| s.contains("draft kept"));
    let worker = d.worker();
    first.send(b"\x1b[19~"); // F8
    assert_eq!(first.wait_exit_code(15), Some(0));
    let state = std::process::Command::new("ps").args(["-o", "stat=", "-p", &worker.to_string()]).output().unwrap();
    let state = String::from_utf8(state.stdout).unwrap();
    assert!(!state.trim().is_empty() && !state.contains('T'), "the worker is gone or stopped: {state:?}");

    let mut second = d.attach().no_term_probe().pty(COLS, ROWS);
    second.wait_screen("the draft in the new terminal", |s| s.contains("draft kept"));
    second.prompt_screen("", "an answer", |s| s.contains("ANSWER_AFTER_SUSPEND"));
}

/// While `$EDITOR` has the terminal, a new terminal belongs to it: it is asked to draw itself and
/// gets nothing from the TUI, which comes back when the editor is done.
#[test]
fn pty_an_attach_during_the_external_editor_leaves_the_terminal_to_it() {
    use std::os::unix::fs::PermissionsExt;
    let Some(d) = Detachable::new("pty_an_attach_during_the_external_editor_leaves_the_terminal_to_it") else {
        return;
    };
    let (editor, done) = (d.path().join("editor.sh"), d.path().join("editor-done"));
    let script = format!(
        "#!/bin/sh\ntrap 'printf ED_REDRAWN' WINCH\nprintf ED_READY\nuntil [ -e '{}' ]; do sleep 0.05; done\nprintf 'edited text\\n' > \"$1\"\n",
        done.display()
    );
    std::fs::write(&editor, script).unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut first = d.start(json!([])).env("EDITOR", &editor).env("VISUAL", &editor).no_term_probe().pty(COLS, ROWS);
    first.wait_screen("the input box", |s| s.contains(READY));
    first.send(b"\x07"); // Ctrl+G
    first.wait_text("the editor", |s| s.contains("ED_READY"));
    first.hang_up();
    first.wait_exit(15);

    // the same size: the kernel alone would not signal anything
    let second = d.attach().no_term_probe().pty(COLS, ROWS);
    second.wait_text("the editor to draw itself again", |s| s.contains("ED_REDRAWN"));
    // sleep-ok: negative check, nothing of the TUI may follow while the editor runs
    std::thread::sleep(Duration::from_millis(300));
    let during = second.text();
    assert!(!during.contains("\x1b[?") && !during.contains(READY), "the TUI drew into the editor: {during:?}");
    std::fs::write(&done, "").unwrap();
    second.wait_screen("the edited text", |s| s.contains("edited text"));
    assert!(second.text().contains("\x1b[?2004h"), "the TUI's modes are on again");
}

/// What the session knows about its terminal comes from the one it is attached to: the same as
/// when it had been started there.
#[test]
fn pty_an_attach_asks_the_new_terminal_what_it_can_do() {
    let Some(d) = Detachable::new("pty_an_attach_asks_the_new_terminal_what_it_can_do") else { return };
    // the first terminal knows the kitty keyboard, grapheme clusters and synchronized output and
    // has cells of 10x20 pixels; the second one knows none of it and has cells of 16x32
    const FIRST: &[u8] = b"\x1b[?2026;2$y\x1b[?2027;1$y\x1b[?1u\x1b[1;1R\x1b[?62;4c";
    const SECOND: &[u8] = b"\x1b[?2026;0$y\x1b[?2027;0$y\x1b[1;1R\x1b[?1;2c";
    let caps = |file: &Path| -> Value {
        let mut caps: Value =
            std::fs::read_to_string(file).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        if let Some(caps) = caps.as_object_mut() {
            // where the live area is depends on what was drawn, not on the terminal
            caps.remove("position_known");
        }
        caps
    };

    let (embedded, expected) = MareCmd::new().faux(json!([])).report("ui/caps");
    let embedded = embedded.respond(answer_probes(SECOND)).pty_pixels(1600, 960).pty(COLS, ROWS);
    wait_until("the probed caps of an embedded session", || caps(&expected)["da1"] == json!([1, 2]));
    let expected = caps(&expected);
    assert_eq!(expected["cell_px"], json!([16, 32]));
    drop(embedded);

    let (start, reported) = d.start(json!([])).report("ui/caps");
    let mut first = start.respond(answer_probes(FIRST)).pty_pixels(1000, 600).pty(COLS, ROWS);
    wait_until("the caps of the first terminal", || caps(&reported)["da1"] == json!([62, 4]));
    let before = caps(&reported);
    assert_eq!((&before["cell_px"], &before["kitty_keyboard"]), (&json!([10, 20]), &json!(true)), "{before}");
    first.hang_up();
    first.wait_exit(15);

    let second = d.attach().respond(answer_probes(SECOND)).pty_pixels(1600, 960).pty(COLS, ROWS);
    second.wait_screen("the session", |s| s.contains(READY));
    wait_until("the caps of the second terminal", || caps(&reported)["da1"] == json!([1, 2]));
    assert_eq!(caps(&reported), expected);
    assert!(!second.text().contains("\x1b[>5u"), "the second terminal does not know the kitty keyboard");
}

/// Without a sandbox that can hide the attach socket the session is an ordinary one, and says so.
#[test]
fn pty_a_session_the_sandbox_cannot_protect_is_not_detachable() {
    let home = tempfile::tempdir().unwrap();
    let mut p = MareCmd::new()
        .home_dir(home.path())
        .faux(json!([]))
        .env("MARE_DETACHABLE", "1")
        .env("MARE_SANDBOX_BACKEND", "none")
        .no_term_probe()
        .pty(COLS, ROWS);
    p.wait_screen("the notice", |s| s.contains("not detachable") && s.contains(READY));
    assert!(!home.path().join("state/attach").exists());
    p.hang_up();
    p.wait_exit(15);
}
