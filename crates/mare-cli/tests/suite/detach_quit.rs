//! Detachable sessions P4: `/detach`, the quit dialog, `Ctrl+Z` inside modals, and narrow/a11y
//! rendering.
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

    fn start(&self, script: Value) -> MareCmd {
        self.cmd().faux(script).env("MARE_DETACHABLE", "1")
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

    fn attach(&self, target: &str) -> MareCmd {
        self.cmd().no_init().args(["--set", "plugins.onboarding.plugins=false", "bg", "attach", target])
    }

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

fn slow_bash_script(gate: &Path, started: &Path) -> Value {
    let cmd = format!(
        "touch '{}'; echo TOOL_STARTED; while [ ! -f '{}' ]; do sleep 0.05; done; echo DONE_TURN",
        started.display(),
        gate.display()
    );
    json!([
        { "tool_calls": [{ "name": "bash", "arguments": { "command": cmd, "description": "wait" } }] },
        { "text": "TURN_COMPLETE" }
    ])
}

/// `/detach` is available in a detachable session and releases the terminal while keeping the
/// worker alive; it is absent in a non-detachable session.
#[test]
fn pty_slash_detach_command_only_in_detachable_and_detaches() {
    let Some(d) = Detachable::new("pty_slash_detach_command_only_in_detachable_and_detaches") else { return };
    let mut det =
        d.start(json!([{ "text": "OK" }])).args(["--set", "peer.name=slash-det"]).no_term_probe().pty(COLS, ROWS);
    det.wait_screen("ready", |s| s.contains(READY));
    det.prompt_screen("hi", "first reply", |s| s.contains("OK") && s.contains(READY));
    let worker = d.worker();

    det.send(b"/detach\r");
    assert_eq!(det.wait_exit_code(15), Some(0));
    let state = std::process::Command::new("ps").args(["-o", "stat=", "-p", &worker.to_string()]).output().unwrap();
    let state = String::from_utf8(state.stdout).unwrap();
    assert!(!state.trim().is_empty() && !state.contains('T'), "worker not running: {state:?}");

    let out = d.run_bg(&["bg", "stop", "slash-det"]);
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));

    // Non-detachable session must not list `/detach`.
    let non_home = tempfile::tempdir().unwrap();
    let mut non =
        MareCmd::new().home_dir(non_home.path()).faux(json!([{ "text": "HI" }])).no_term_probe().pty(COLS, ROWS);
    non.wait_screen("non-detachable ready", |s| s.contains(READY));
    non.prompt_screen("hi", "warmed up", |s| s.contains("HI") && s.contains(READY));
    non.send(b"/detach\r");
    non.wait_screen("unknown command notice", |s| s.to_ascii_lowercase().contains("unknown command"));
    non.send(b"/quit\r");
    assert_eq!(non.wait_exit_code(15), Some(0));
}

/// Port of Codex `background_exit_tests.rs:438` and `:499`:
/// On a narrow 60-col terminal in screen-reader mode, `/exit` while a turn runs shows all three
/// choices in full with the quoted `mare bg attach` command, Esc dismisses it, and choosing
/// "Keep running in the background" detaches without interrupting the turn.
#[test]
fn pty_quit_dialog_narrow_and_keep_running_preserves_turn() {
    let Some(d) = Detachable::new("pty_quit_dialog_narrow_and_keep_running_preserves_turn") else { return };
    let gate = d.path().join("release");
    let started = d.path().join("started");
    let script = slow_bash_script(&gate, &started);
    let mut first = d
        .start(script)
        .setup("plugins = { permissions = { preset = \"full-access\", untrusted_preset = \"full-access\" } }")
        .args(["--set", "peer.name=my 'proj'"])
        .env("MARE_TERMINAL_CAPS", r#"[{"caps":{"screen_reader":true,"prefers_reduced_motion":true}}]"#)
        .no_term_probe()
        .pty(60, 24);
    first.wait_screen("ready", |s| s.contains(READY));
    first.prompt_screen("run it", "turn bash started", |s| s.contains("TOOL_STARTED"));
    wait_until("turn bash command started", || started.exists());

    // Open quit dialog via `/exit`
    first.send(b"/exit\r");
    first.wait_screen("three-choice quit dialog", |s| {
        let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
        joined.contains("Keep running in the background")
            && joined.contains("Stop and quit")
            && joined.contains("Stay")
            && joined.contains("Return to this session")
            && joined.contains("mare bg attach 'my '\\''proj'\\'''")
    });

    // Esc dismisses and leaves session running
    first.send(b"\x1b");
    first.wait_screen("dialog dismissed", |s| !s.contains("Work is still running"));
    assert!(d.worker() > 0);

    // Re-open quit dialog and choose default (Keep running in the background)
    first.send(b"/exit\r");
    first.wait_screen("quit dialog reopened", |s| s.contains("Keep running in the background"));
    first.send(b"\r");
    assert_eq!(first.wait_exit_code(15), Some(0));

    // Confirm listed in `mare bg list` and reattach shows completed turn
    let list_out = d.run_bg(&["bg", "list", "--json"]);
    assert!(list_out.status.success());
    let list: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");

    std::fs::write(&gate, "go").unwrap();
    let mut second = d.attach("my 'proj'").no_term_probe().pty(COLS, ROWS);
    second.wait_screen("turn completed and idle prompt after reattach", |s| {
        s.contains("TURN_COMPLETE") && s.contains(READY) && !s.contains("Work is still running")
    });
    second.send(b"/quit\r");
    assert_eq!(second.wait_exit_code(15), Some(0));
}

/// Choosing "Stop and quit" stops the running turn/worker, and pressing Ctrl+C while the quit
/// dialog is open exits immediately instead of trapping the user.
#[test]
fn pty_quit_dialog_stop_and_ctrl_c_exit_immediately() {
    let Some(d) = Detachable::new("pty_quit_dialog_stop_and_ctrl_c_exit_immediately") else { return };
    let gate = d.path().join("release");
    let started = d.path().join("started");
    let script = slow_bash_script(&gate, &started);
    let mut first = d
        .start(script)
        .setup("plugins = { permissions = { preset = \"full-access\", untrusted_preset = \"full-access\" } }")
        .args(["--set", "peer.name=stop-me"])
        .no_term_probe()
        .pty(COLS, ROWS);
    first.wait_screen("ready", |s| s.contains(READY));
    first.prompt_screen("run it", "turn bash started", |s| s.contains("TOOL_STARTED"));
    wait_until("turn bash command started", || started.exists());
    let worker = d.worker();

    first.send(b"/exit\r");
    first.wait_screen("quit dialog open", |s| s.contains("Work is still running"));
    // Down selects "Stop and quit", Enter exits.
    first.send(b"\x1b[B\r");
    assert_eq!(first.wait_exit_code(15), Some(0));
    wait_until("worker exited", || d.sockets().is_empty() && !pid_alive(worker));

    // Ctrl+C while the quit dialog is open exits immediately.
    let gate2 = d.path().join("release2");
    let started2 = d.path().join("started2");
    let script2 = slow_bash_script(&gate2, &started2);
    let mut second = d
        .start(script2)
        .setup("plugins = { permissions = { preset = \"full-access\", untrusted_preset = \"full-access\" } }")
        .args(["--set", "peer.name=ctrlc-quit"])
        .no_term_probe()
        .pty(COLS, ROWS);
    second.wait_screen("ready", |s| s.contains(READY));
    second.prompt_screen("run again", "second bash started", |s| s.contains("TOOL_STARTED"));
    wait_until("second bash command started", || started2.exists());
    second.send(b"/exit\r");
    second.wait_screen("second quit dialog open", |s| s.contains("Work is still running"));
    second.send(b"\x03");
    assert_eq!(second.wait_exit_code(15), Some(0));
    wait_until("second worker exited", || d.sockets().is_empty());
}

/// `Ctrl+Z` detaches even while the `/resume` picker modal is open.
#[test]
fn pty_ctrl_z_detaches_while_resume_picker_open() {
    let Some(d) = Detachable::new("pty_ctrl_z_detaches_while_resume_picker_open") else { return };
    let mut first =
        d.start(json!([{ "text": "HI" }])).args(["--set", "peer.name=picker-det"]).no_term_probe().pty(COLS, ROWS);
    first.wait_screen("ready", |s| s.contains(READY));
    first.prompt_screen("hello", "assistant replied", |s| s.contains("HI") && s.contains(READY));
    let worker = d.worker();

    first.send(b"/resume\r");
    first.wait_screen("resume picker open", |s| s.contains("Resume") || s.contains("No saved sessions"));
    first.send(b"\x1a");
    assert_eq!(first.wait_exit_code(15), Some(0));
    let state = std::process::Command::new("ps").args(["-o", "stat=", "-p", &worker.to_string()]).output().unwrap();
    let state = String::from_utf8(state.stdout).unwrap();
    assert!(!state.trim().is_empty() && !state.contains('T'), "worker stopped or gone: {state:?}");

    let out = d.run_bg(&["bg", "stop", "picker-det"]);
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
}

/// Real-service PTY regression: when the running turn ends while the quit dialog is open (even
/// though unified status stays `blocked` because of the dialog itself), the dialog closes on its
/// own instead of staying open and detaching an idle session on Enter.
#[test]
fn pty_quit_dialog_closes_when_turn_ends_while_open() {
    let Some(d) = Detachable::new("pty_quit_dialog_closes_when_turn_ends_while_open") else { return };
    let gate = d.path().join("release");
    let started = d.path().join("started");
    let script = slow_bash_script(&gate, &started);
    let mut first = d
        .start(script)
        .setup("plugins = { permissions = { preset = \"full-access\", untrusted_preset = \"full-access\" } }")
        .args(["--set", "peer.name=stale-turn"])
        .no_term_probe()
        .pty(90, 24);
    first.wait_screen("ready", |s| s.contains(READY));
    first.prompt_screen("run it", "turn bash started", |s| s.contains("TOOL_STARTED"));
    wait_until("turn bash command started", || started.exists());
    let worker = d.worker();

    first.send(b"/exit\r");
    first.wait_screen("quit dialog open", |s| {
        s.contains("Work is still running") && s.contains("Stops the current turn")
    });

    // Release the turn while the dialog is open; the stale dialog must close on its own.
    std::fs::write(&gate, "go").unwrap();
    first.wait_screen("dialog closed and turn complete at idle prompt", |s| {
        s.contains("TURN_COMPLETE") && s.contains(READY) && !s.contains("Work is still running")
    });
    // Pressing Enter at the idle prompt must NOT detach the session.
    first.send(b"\r");
    assert!(pid_alive(worker), "worker must remain attached and alive");
    first.send(b"/quit\r");
    assert_eq!(first.wait_exit_code(15), Some(0));
    wait_until("worker exited", || d.sockets().is_empty() && !pid_alive(worker));
}

/// Real-service PTY regression: a background job alone (with the input line idle) must say
/// "Stops 1 job" and never "the current turn", and when a running turn ends while a background
/// job keeps running, the open dialog must refresh in place to "Stops 1 job".
#[test]
fn pty_quit_dialog_job_only_and_partial_refresh() {
    let Some(d) = Detachable::new("pty_quit_dialog_job_only_and_partial_refresh") else { return };
    let job_gate = d.path().join("job_release");
    let job_started = d.path().join("job_started");
    let turn_gate = d.path().join("turn_release");
    let turn_started = d.path().join("turn_started");
    let bg_cmd = format!(
        "touch '{}'; while [ ! -f '{}' ]; do sleep 0.05; done; echo BG_JOB_DONE",
        job_started.display(),
        job_gate.display()
    );
    let fg_cmd = format!(
        "touch '{}'; echo FG_STARTED; while [ ! -f '{}' ]; do sleep 0.05; done; echo FG_DONE",
        turn_started.display(),
        turn_gate.display()
    );
    let script = json!([
        {
            "tool_calls": [
                {
                    "name": "bash",
                    "arguments": {
                        "command": bg_cmd,
                        "description": "slow bg job",
                        "run_in_background": true
                    }
                },
                {
                    "name": "bash",
                    "arguments": {
                        "command": fg_cmd,
                        "description": "slow fg turn"
                    }
                }
            ]
        },
        { "text": "FG_TURN_DONE" },
        { "text": "BG_JOB_WAKE_DONE" }
    ]);
    let mut first = d
        .start(script)
        .setup("plugins = { permissions = { preset = \"full-access\", untrusted_preset = \"full-access\" } }")
        .args(["--set", "peer.name=job-truth"])
        .no_term_probe()
        .pty(90, 24);
    first.wait_screen("ready", |s| s.contains(READY));
    first.prompt_screen("start both", "fg started", |s| s.contains("FG_STARTED"));
    wait_until("bg job started", || job_started.exists());
    wait_until("fg turn started", || turn_started.exists());

    // Both job and turn run: dialog says both.
    first.send(b"/exit\r");
    first.wait_screen("job and turn dialog", |s| {
        s.contains("Work is still running") && s.contains("Stops 1 job and the current turn")
    });

    // Finish only the turn while the dialog stays open; dialog refreshes to job only.
    std::fs::write(&turn_gate, "go").unwrap();
    first.wait_screen("refreshed job-only dialog", |s| {
        s.contains("Work is still running") && s.contains("Stops 1 job") && !s.contains("the current turn")
    });

    // Dismiss with Esc, reopen with only the background job running (idle input line).
    first.send(b"\x1b");
    first.wait_screen("dialog dismissed", |s| !s.contains("Work is still running") && s.contains("FG_TURN_DONE"));
    first.send(b"/exit\r");
    first.wait_screen("job-only dialog after reopen", |s| {
        s.contains("Work is still running") && s.contains("Stops 1 job") && !s.contains("the current turn")
    });

    // Clean up and wait for the background job's wake turn to settle back to the idle prompt.
    std::fs::write(&job_gate, "go").unwrap();
    first.wait_screen("dialog closed and wake turn finished at idle prompt", |s| {
        !s.contains("Work is still running") && s.contains("BG_JOB_WAKE_DONE") && s.contains(READY)
    });
    first.send(b"/quit\r");
    assert_eq!(first.wait_exit_code(15), Some(0));
    wait_until("worker exited", || d.sockets().is_empty());
}
