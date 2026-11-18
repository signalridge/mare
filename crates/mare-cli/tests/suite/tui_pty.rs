//! SPEC §8 TUI e2e, floor layer: the real `mare` binary in a pseudo-terminal (mare's own
//! `mare_binding::platform::Terminal`, the one the `pty` primitive runs programs on), after
//! pi `packages/tui/test/exit-restore.test.ts` — only what needs a real process: the terminal is
//! restored on exit, a hangup exits with the session on disk, and Ctrl+C's two levels.
//!
//! Unix: openpty. Windows: a ConPTY (the same `Terminal`, created by mare itself); closing it is
//! the hangup (its console's clients get CTRL_CLOSE_EVENT). ConPTY renders the console's buffer
//! instead of passing mare's bytes through, so byte-level checks differ per platform (marked).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common::*;

const INPUT_BOX: &str = "╰";

fn start_pty(
    script: Value,
    stty_after: bool,
    setup: &str,
    init_tail: &str,
    extra_env: &[(&str, String)],
) -> PtySession {
    let mut cmd = MareCmd::new().faux(script).setup(setup).init_tail(init_tail).no_term_probe();
    for (k, v) in extra_env {
        cmd = cmd.env(k, v);
    }
    if stty_after {
        let stty = stty_file(cmd.home_path()).to_string_lossy().into_owned();
        let mare = mare_pty_program(&mut Vec::new()).to_string();
        cmd = cmd.shell_wrap(
            "sh",
            vec![
                "-c".to_string(),
                "\"$0\" --set plugins.onboarding.extras=false; stty -a > \"$1\"".to_string(),
                mare,
                stty,
            ],
        );
    }
    cmd.pty(100, 30)
}

fn stty_file(home: &Path) -> PathBuf {
    home.join("stty-after")
}

#[test]
fn quitting_restores_the_terminal() {
    // Unix: a shell owns the tty and records `stty -a` after mare exits (Windows has no stty: its
    // console mode restore is covered by `mare-tui` unit tests)
    let mut p = start_pty(json!([]), cfg!(unix), "", "", &[]);
    p.wait_text("the input box", |s| s.contains(INPUT_BOX));
    let startup = p.text();
    p.send(b"\x04"); // Ctrl+D on an empty input quits
    p.wait_exit(15);
    // the shell recorded the tty state after mare exited: cooked again
    #[cfg(unix)]
    {
        let end = Instant::now() + Duration::from_secs(WAIT_SECS);
        while !stty_file(p.home_path()).exists() && Instant::now() < end {
            // sleep-ok: polls for the stty file the child writes, until the deadline
            std::thread::sleep(Duration::from_millis(20));
        }
        let stty = std::fs::read_to_string(stty_file(p.home_path())).unwrap_or_default();
        let flags: Vec<&str> = stty.split_whitespace().collect();
        assert!(flags.contains(&"icanon") && flags.contains(&"echo"), "tty left in raw mode: {stty}");
    }
    // the last bytes undo what startup enabled
    let out = p.text();
    let restore = tail(&out, 800);
    for (seq, what) in [("\x1b[?2004l", "bracketed paste off"), ("\x1b[?25h", "cursor shown")] {
        assert!(restore.contains(seq), "missing {what}: {restore:?}");
    }
    // Windows: ConPTY asks its host for focus events itself (the ?1004h at startup is its own)
    // and keeps them; mare's ?1004l stays in the console (its ?2004l right before it gets through)
    if cfg!(unix) && startup.contains("\x1b[?1004h") {
        assert!(restore.contains("\x1b[?1004l"), "focus reporting left on: {restore:?}");
    }
    if startup.contains("\x1b[>") {
        assert!(restore.contains("\x1b[<"), "keyboard enhancement flags not popped: {restore:?}");
    }
}

#[test]
fn a_hangup_exits_with_the_session_on_disk() {
    let mut p = start_pty(json!([{ "text": "remember this answer" }]), false, "", "", &[]);
    p.wait_text("the input box", |s| s.contains(INPUT_BOX));
    p.prompt("keep me", "the answer", |s| s.contains("remember this answer"));
    p.hang_up();
    let _ = p.wait_exit(15);
    let sessions = p.home_path().join("state/sessions");
    let mut found = false;
    for f in walk(&sessions) {
        let body = std::fs::read_to_string(&f).unwrap_or_default();
        if body.contains("keep me") && body.contains("remember this answer") {
            found = true;
        }
    }
    assert!(found, "the session with both messages was persisted under {}", sessions.display());
}

#[test]
fn ctrl_c_interrupts_the_turn_then_quits() {
    let slow = "z".repeat(3000);
    let mut p = start_pty(json!([{ "text": slow, "delay_ms": 20 }]), false, "", "", &[]);
    p.wait_text("the input box", |s| s.contains(INPUT_BOX));
    p.prompt("go slowly", "streaming", |s| s.contains("zzzzzzzz"));
    // first level: interrupts the turn — the stream stops — and mare keeps running
    p.send(b"\x03");
    let zs = |s: &str| s.matches('z').count();
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let a = zs(&p.text());
        std::thread::sleep(Duration::from_millis(400));
        if zs(&p.text()) == a {
            break;
        }
        assert!(Instant::now() < end, "the stream kept going after Ctrl+C");
    }
    // the turn ended as interrupted (counting z bytes can't tell: redraws repeat them)
    p.wait_text("the interrupted closing line", |s| s.contains("interrupted"));
    assert!(p.running(), "one Ctrl+C must not quit");
    // second level: on an empty input, Ctrl+C twice quits
    p.send(b"\x03");
    p.send(b"\x03");
    p.wait_exit(15);
}

/// SPEC §6.8.1 row 4: Ctrl+C interrupts a running command — its process group gets the polite
/// stop (SIGTERM, then SIGKILL after the grace period) — and a second Ctrl+C while it is still
/// stopping SIGKILLs the whole group at once. The command (`sh`, which keeps ignored signals
/// ignored in its children, unlike zsh) and its child ignore INT and TERM, so the leader stays
/// and the stop waits out its 3 s grace before SIGKILL — unless forced.
// Unix only: on Windows every stop ends the job at once (`platform::signal_tree`), no grace to force
#[cfg(unix)]
#[test]
fn a_second_ctrl_c_while_stopping_sigkills_the_process_group() {
    let script = json!([
        { "tool_calls": [{ "name": "bash", "arguments": {
            "command": "exec /bin/sh -c 'trap \"\" INT TERM; sleep 60 & echo SLEEPPID=$!; wait'", "description": "stubborn" } }] },
        { "text": "unreachable" }
    ]);
    // a command of its own (a job), not the persistent shell: the job's stop has the 3 s grace.
    // No sandbox, also in this untrusted temp folder: under bwrap (Linux, `--unshare-pid`) `$!`
    // is a pid in the sandbox's namespace, which the probes below can't see from here
    let mut p = start_pty(
        script,
        false,
        "plugins = { tools = { shell_session = \"fresh\" }, permissions = { preset = \"full-access\", untrusted_preset = \"full-access\" } }",
        "",
        &[],
    );
    p.wait_text("the input box", |s| s.contains(INPUT_BOX));
    p.prompt("go", "the command", |s| screen(s).contains("SLEEPPID="));
    let end = Instant::now() + Duration::from_secs(60);
    let pid = loop {
        // the live output under the running command (`echo $!`)
        let sc = screen(&p.text());
        if let Some(pid) = sc
            .split("SLEEPPID=")
            .skip(1)
            .find_map(|r| r.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<i32>().ok())
        {
            break pid;
        }
        assert!(Instant::now() < end, "the command never started; screen:\n{}", screen(&p.text()));
        std::thread::sleep(Duration::from_millis(20));
    };
    // SAFETY: probing a pid with signal 0 sends nothing. A killed process whose new parent
    // doesn't reap it (a container's PID 1) stays a zombie that signal 0 still finds: not alive
    let alive = |pid: i32| {
        let exists = unsafe { libc::kill(pid, 0) } == 0;
        exists
            && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| s.rsplit_once(')').is_some_and(|(_, r)| r.trim_start().starts_with('Z')))
    };
    assert!(alive(pid));
    p.send(b"\x03");
    p.wait_text("the stopping hint", |s| s.contains("Ctrl+C again to force"));
    assert!(alive(pid), "INT and TERM are ignored: still running");
    let forced = Instant::now();
    p.send(b"\x03");
    while alive(pid) {
        assert!(
            forced.elapsed() < Duration::from_secs(5),
            "the second Ctrl+C didn't SIGKILL the group; output tail: {:?}",
            tail(&p.text(), 600)
        );
        // sleep-ok: polls the process group until it is gone or the 5 s deadline; no exit event for it
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(p.running(), "forcing the stop doesn't quit");
    // the killed job is reaped asynchronously: until then it still counts as running and Ctrl+D
    // rightly asks "exit and stop it?" — quit once the stopping state is over
    let end = Instant::now() + Duration::from_secs(WAIT_SECS);
    while screen(&p.text()).contains("Ctrl+C again to force") {
        assert!(Instant::now() < end, "the stop never finished; screen:\n{}", screen(&p.text()));
        // sleep-ok: polls the PTY screen until the stop finishes or the deadline
        std::thread::sleep(Duration::from_millis(20));
    }
    p.send(b"\x04");
    p.wait_exit(15);
}

/// The output as the terminal shows it (for failure messages).
fn screen(out: &str) -> String {
    render_screen(out.as_bytes(), 100, 30)
}

/// A startup refusal may already be in the transcript while a retry Enter is still being
/// refused by the host. Observe this config refusal and its restored editor on the live screen.
pub(super) fn config_refusal_restored(screen: &str) -> bool {
    let refused = screen.split("not sent:").skip(1).any(|tail| {
        let paragraph = tail.split("\n\n").next().unwrap_or_default();
        let message = paragraph.split_whitespace().collect::<Vec<_>>().join(" ");
        message.starts_with("init.lua has an error") && message.contains("BROKEN config line")
    });
    refused && screen.lines().any(|line| line.starts_with("│ ❯ hello ") && line.trim_end().ends_with('│'))
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else if p.extension().is_some_and(|x| x == "jsonl") {
                out.push(p);
            }
        }
    }
    out
}

/// The terminal disappears without a SIGHUP: stdin is a pty that is *not* mare's controlling
/// terminal (no TIOCSCTTY), so closing the master only shows up as EOF/EIO on reads. mare must
/// quit, not spin. crossterm 0.29 retried that read forever at 100% CPU; termina reports it
/// (`UnexpectedEof`), `mare_tui::tty::Events` hands it to the loop and the app treats it as a hangup.
// Unix only: a tty that isn't the controlling one has no Windows counterpart (closing the
// pseudoconsole is `a_hangup_exits_with_the_session_on_disk`)
#[cfg(unix)]
#[test]
fn a_terminal_gone_without_sighup_still_exits() {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let tmp = home.path().join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty writes two fds into the out-params; null name/termios/winsize are allowed
    let rc = unsafe {
        libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
    };
    assert_eq!(rc, 0, "openpty");
    // SAFETY: both fds were just created by openpty and are owned here
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // openpty fds are inheritable: mare must not get a copy of the master (it would keep the
    // terminal open), so mark both close-on-exec (stdio is dup2'ed and so not affected)
    for fd in [&master, &slave] {
        // SAFETY: F_SETFD on a valid fd
        unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(fd), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let ws = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCSWINSZ reads one winsize from a valid pointer on a valid fd
    unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&slave), libc::TIOCSWINSZ, &ws) };
    let mut cmd = mare_cmd();
    cmd.args(["--model", "faux/echo"])
        .current_dir(work.path())
        .env("MARE_HOME", home.path())
        .env("TMPDIR", &tmp)
        .env("TMP", &tmp)
        .env("TEMP", &tmp)
        .env("TERM", "xterm-256color")
        .env("MARE_NO_TERM_PROBE", "1")
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe; no controlling terminal is acquired afterwards
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    // This raw terminal deliberately bypasses Terminal::spawn to avoid TIOCSCTTY.
    let mut child = ChildGroup(cmd.spawn().unwrap());
    // the Command keeps its Stdio (slave) fds open: drop it with ours, so only mare holds the tty
    drop(cmd);
    drop(slave);
    // read until the input box is drawn, then close the terminal
    let mut file = std::fs::File::from(master);
    let mut seen = Vec::new();
    let end = Instant::now() + Duration::from_secs(60);
    let mut buf = [0u8; 8192];
    let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
    while !String::from_utf8_lossy(&seen).contains(INPUT_BOX) {
        assert!(Instant::now() < end, "no input box: {:?}", tail(&String::from_utf8_lossy(&seen), 400));
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd
        if unsafe { libc::poll(&mut pfd, 1, 50) } > 0 {
            match file.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
            }
        }
    }
    drop(file);
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        if child.0.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() > end {
            let _ = child.0.kill();
            panic!("mare kept running after its terminal closed without a SIGHUP");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// SPEC §3.6 part five (Claude Code's "Settings Error" dialog before the REPL): a failing
/// init.lua asks first — the file and line, the error, three choices. Continue starts the UI with
/// prompts refused; Exit leaves with status 2.
#[test]
fn a_broken_init_lua_asks_before_the_ui() {
    let broken = "\nerror('BROKEN config line')\n";
    let mut p = start_pty(json!([]), false, "", broken, &[]);
    p.wait_text("the dialog", |s| s.contains("Config error") && s.contains("BROKEN config line"));
    let shown = p.text();
    assert!(shown.contains("init.lua has an error") && shown.contains("init.lua:3"), "{}", tail(&shown, 1500));
    assert!(!shown.contains("Ask mare anything"), "the dialog comes before the main UI");
    p.send(b"3");
    p.wait_text("the main UI", |s| s.contains("Ask mare anything"));
    p.prompt("hello", "the config refusal and restored draft", |s| config_refusal_restored(&screen(s)));
    // the refused text is back in the input box: one Ctrl+C clears it, two more quit
    p.send(b"\x03");
    // sleep-ok: gives the TUI the first Ctrl+C as a separate keypress before the next ones
    std::thread::sleep(Duration::from_millis(200));
    p.send(b"\x03\x03");
    p.wait_exit(15);

    let mut p = start_pty(json!([]), false, "", broken, &[]);
    p.wait_text("the dialog", |s| s.contains("Config error"));
    p.send(b"2");
    assert!(!p.wait_exit(15), "Exit leaves with a failure status");
}

/// Open in editor: the editor gets the file (here a script that removes the bad line), the
/// config runs again, and the UI starts with nothing blocked.
#[test]
fn the_config_error_dialog_opens_the_editor_and_rechecks() {
    let dir = tempfile::tempdir().unwrap();
    // the "editor": drops the BROKEN line from the file it is given (its last argument)
    #[cfg(unix)]
    let fixer = {
        let fixer = dir.path().join("fix-config");
        std::fs::write(
            &fixer,
            "#!/bin/sh\nfor f; do :; done\ngrep -v BROKEN \"$f\" > \"$f.new\" && mv \"$f.new\" \"$f\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fixer, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        fixer
    };
    // Windows: a batch file (mare passes just the file: `fix-config` has no known line syntax)
    #[cfg(windows)]
    let fixer = {
        let fixer = dir.path().join("fix-config.cmd");
        std::fs::write(
            &fixer,
            "@echo off\r\nfindstr /v BROKEN \"%~1\" > \"%~1.new\"\r\nmove /y \"%~1.new\" \"%~1\" > nul\r\n",
        )
        .unwrap();
        fixer
    };
    let editor = fixer.to_string_lossy().into_owned();
    let env = [("VISUAL", editor.clone()), ("EDITOR", editor)];
    let mut p = start_pty(json!([{ "text": "fixed and answered" }]), false, "", "error('BROKEN')\n", &env);
    p.wait_text("the dialog", |s| s.contains("Config error"));
    p.send(b"\r");
    p.wait_text("the main UI", |s| s.contains("Ask mare anything"));
    p.prompt("hello", "the answer", |s| s.contains("fixed and answered"));
    p.send(b"\x03\x03");
    p.wait_exit(15);
}
