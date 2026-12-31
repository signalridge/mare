//! TUI e2e, floor layer: the real `mare` binary in a pseudo-terminal (mare's own
//! `mare_binding::platform::Terminal`, the one the `pty` primitive runs programs on) — only what
//! needs a real process: the terminal is
//! restored on exit, a hangup exits with the session on disk, and Ctrl+C's two levels.
//!
//! Unix: openpty. Windows: a ConPTY (the same `Terminal`, created by mare itself); closing it is
//! the hangup (its console's clients get CTRL_CLOSE_EVENT). ConPTY renders the console's buffer
//! instead of passing mare's bytes through, so byte-level checks differ per platform (marked).

#[cfg(unix)]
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
                "\"$0\" --set plugins.onboarding.plugins=false; stty -a > \"$1\"".to_string(),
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

/// Ctrl+C interrupts a running command — its process group gets the polite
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
            .find_map(|r| r.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u32>().ok())
        {
            break pid;
        }
        assert!(Instant::now() < end, "the command never started; screen:\n{}", screen(&p.text()));
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(pid_alive(pid));
    p.send(b"\x03");
    p.wait_text("the stopping hint", |s| s.contains("Ctrl+C again to force"));
    assert!(pid_alive(pid), "INT and TERM are ignored: still running");
    let forced = Instant::now();
    p.send(b"\x03");
    while pid_alive(pid) {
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

#[test]
fn conpty_wrapped_box_rows_still_satisfy_config_refusal_restored() {
    let cols = 100usize;
    let pad = |s: &str| {
        let w = s.chars().count();
        format!("{s}{}", " ".repeat(cols - w))
    };
    // Simulate ConPTY writing a space-cleared blank row and consecutive 100-column box rows
    // without `\r\n` between them so vt100 marks each row as auto-wrapped.
    let top = format!("╭{}╮", "─".repeat(cols - 2));
    let mid = format!("│ ❯ hello{}│", " ".repeat(cols - 10));
    let bot = format!("╰{}╯", "─".repeat(cols - 2));
    let status = pad("  PARTIAL · Shift+Tab mode        config error · /reload · Faux Echo");
    let raw = format!(
        "\x1b[20;1H  not sent: init.lua has an error — init.lua:3: BROKEN config line\r\n\
         \x1b[25;1H{blank}{top}{mid}{bot}{status}",
        blank = " ".repeat(cols),
    );
    assert!(config_refusal_restored(&screen(&raw)), "rendered screen:\n{}", screen(&raw));
}

pub(super) fn walk(dir: &Path) -> Vec<PathBuf> {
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
        .env("MARE_TERMINAL_CAPS", r#"[{"caps":{"screen_reader":false,"prefers_reduced_motion":false}}]"#)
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

/// Startup settings error dialog: a failing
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
    // The refused text is back in the input box: Ctrl+C clears it, then quits. On a slow machine
    // `prompt` may have sent one more Enter, which brings the text back again: press until mare exits.
    let end = Instant::now() + Duration::from_secs(15);
    while p.running() && Instant::now() < end {
        p.send(b"\x03");
        let next = Instant::now() + Duration::from_millis(700);
        while p.running() && Instant::now() < next {
            std::thread::sleep(Duration::from_millis(20)); // sleep-ok: poll interval waiting for child exit
        }
    }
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
    // Wait until the turn ends and the idle editor placeholder returns so the two Ctrl+Cs arm and
    // confirm quit rather than interrupting a still-finishing turn.
    p.wait_screen("the turn settled back to idle", |s| {
        s.contains("fixed and answered") && s.contains("Ask mare anything")
    });
    p.send(b"\x03\x03");
    p.wait_exit(15);
}

/// Alt-screen redraw safety: when the `Ctrl+T` transcript overlay is open on the
/// alternate screen, triggering a global `redraw` (`Ctrl+L`) must only repaint the overlay,
/// never emit `CSI 3J` or dump main-screen history onto the alternate screen; closing the
/// overlay leaves the main-screen scrollback intact.
#[cfg(unix)]
#[test]
fn ctrl_l_during_transcript_overlay_redraws_overlay_without_corrupting_main_scrollback() {
    let mut body = String::from("TOP-SCROLLBACK-LINE\n\n");
    for i in 1..=35 {
        use std::fmt::Write as _;
        let _ = write!(body, "history-filler-line-{i}\n\n");
    }
    body.push_str("BOTTOM-ANSWER-LINE");
    let init_tail = "mare.keymap.set('global', '<C-l>', 'redraw')\n";
    let mut p =
        start_pty(json!([{ "text": body }]), false, "terminal = { alternate_screen = \"never\" }", init_tail, &[]);
    p.wait_text("the input box", |s| s.contains(INPUT_BOX));
    p.prompt("show history", "multi-line answer", |s| screen(s).contains("BOTTOM-ANSWER-LINE"));

    // Open Ctrl+T full-screen transcript overlay (alternate screen ?1049h) and jump to top (`g`).
    p.send(b"\x14");
    p.wait_text("alt-screen entered", |s| s.contains("\x1b[?1049h"));
    p.send(b"g");
    p.wait_text("transcript overlay open at top", |s| screen(s).contains("Transcript (expanded)"));
    let mark = p.text().len();

    // Trigger global redraw via Ctrl+L while on the alternate screen.
    p.send(b"\x0c");
    p.wait_text("overlay repainted after Ctrl+L", |s| {
        let tail = &s[mark.min(s.len())..];
        tail.contains("Transcript (expanded)") || tail.contains("\x1b[3J")
    });
    let after_ctrl_l = p.text();
    let during_alt = &after_ctrl_l[mark.min(after_ctrl_l.len())..];
    assert!(
        !during_alt.contains("\x1b[3J"),
        "redraw during alt-screen overlay must never emit CSI 3J (wipes main scrollback): {:?}",
        tail(during_alt, 600)
    );
    assert!(
        screen(&after_ctrl_l).contains("Transcript (expanded)"),
        "overlay must stay cleanly rendered after Ctrl+L:\n{}",
        screen(&after_ctrl_l)
    );

    // Close the overlay (Esc) and verify the main screen + scrollback are intact.
    p.send(b"\x1b");
    p.wait_text("returned to main screen", |s| {
        let after = &s[mark.min(s.len())..];
        after.contains("\x1b[?1049l") && !screen(s).contains("Transcript (expanded)") && screen(s).contains(INPUT_BOX)
    });
    let full = p.text();
    let mut parser =
        vt100::Parser::new(std::num::NonZeroU16::new(30).unwrap(), std::num::NonZeroU16::new(100).unwrap(), 2000);
    parser.process(full.as_bytes());
    let mut main_history = String::new();
    parser.screen_mut().set_scrollback(usize::MAX);
    let max_sb = parser.screen().scrollback();
    let mut offset = max_sb;
    loop {
        parser.screen_mut().set_scrollback(offset);
        main_history.push_str(&parser.screen().contents());
        main_history.push('\n');
        if offset == 0 {
            break;
        }
        offset = offset.saturating_sub(30);
    }
    assert!(
        main_history.contains("TOP-SCROLLBACK-LINE") && main_history.contains("BOTTOM-ANSWER-LINE"),
        "main screen scrollback must remain intact after alt-screen Ctrl+L:\n{main_history}"
    );
    // Wait until the turn is idle so Ctrl+D quits instead of showing "Ctrl+C to stop".
    p.wait_screen("the turn settled back to idle", |s| {
        s.contains("BOTTOM-ANSWER-LINE") && s.contains("Ask mare anything")
    });
    p.send(b"\x04");
    p.wait_exit(WAIT_SECS);
}

/// `--strict-config` refuses to start in TUI mode (both full PTY TUI and `TERM=dumb` plain TUI)
/// with exit code 2 when configuration warnings or config errors are present.
#[test]
fn strict_config_refuses_tui_startup_with_exit_code_2() {
    // 1. Unknown option warning in full TUI mode exits with code 2 before entering the main UI.
    let mut p = MareCmd::new()
        .faux(json!([]))
        .init_tail("mare.o.scrol_lines = 5\n")
        .arg("--strict-config")
        .no_term_probe()
        .pty(100, 30);
    let code = p.wait_exit_code(15);
    let out = p.text();
    assert_eq!(code, Some(2), "TUI --strict-config must exit with code 2; output: {out:?}");
    assert!(
        out.contains("--strict-config") && out.contains("scrol_lines"),
        "TUI --strict-config must report the config warning: {out:?}"
    );
    assert!(!out.contains("Ask mare anything"), "main UI must not start under --strict-config: {out:?}");

    // 2. Syntax/runtime error in init.lua under --strict-config exits immediately with code 2
    // without blocking on the interactive config error dialog.
    let mut p_err = MareCmd::new()
        .faux(json!([]))
        .init_tail("error('BROKEN strict init')\n")
        .arg("--strict-config")
        .no_term_probe()
        .pty(100, 30);
    let err_code = p_err.wait_exit_code(15);
    let err_out = p_err.text();
    assert_eq!(err_code, Some(2), "TUI --strict-config with broken init.lua must exit 2; output: {err_out:?}");
    assert!(err_out.contains("BROKEN strict init"), "broken init.lua message must be reported: {err_out:?}");
    assert!(!err_out.contains("Open in editor"), "interactive dialog must not block --strict-config: {err_out:?}");

    // 3. `TERM=dumb` plain interactive TUI path also honors --strict-config with exit code 2.
    let mut p_dumb = MareCmd::new()
        .faux(json!([]))
        .init_tail("mare.o.scrol_lines = 5\n")
        .arg("--strict-config")
        .env("TERM", "dumb")
        .no_term_probe()
        .pty(100, 30);
    let dumb_code = p_dumb.wait_exit_code(15);
    let dumb_out = p_dumb.text();
    assert_eq!(dumb_code, Some(2), "TERM=dumb --strict-config must exit with code 2; output: {dumb_out:?}");
    assert!(
        dumb_out.contains("--strict-config") && dumb_out.contains("scrol_lines"),
        "TERM=dumb --strict-config must report the config warning: {dumb_out:?}"
    );

    // 4. `#824`: plugin `apply()` failure under `--strict-config` also exits 2 in TUI mode.
    let mut p_plugin = MareCmd::new()
        .faux(json!([]))
        .init_tail("mare.plugin('compact', { threshold_tokens = 0.25 })\n")
        .arg("--strict-config")
        .no_term_probe()
        .pty(100, 30);
    let plugin_code = p_plugin.wait_exit_code(15);
    let plugin_out = p_plugin.text();
    assert_eq!(plugin_code, Some(2), "TUI --strict-config on plugin apply failure must exit 2; output: {plugin_out:?}");
    assert!(
        plugin_out.contains("--strict-config") && plugin_out.contains("compact"),
        "TUI --strict-config must report the plugin setup failure: {plugin_out:?}"
    );
}

/// Regression for #1035: `--strict-config` in TUI and `TERM=dumb` plain modes must re-check
/// `strict_startup_error` after `app/ready` completes so late plugin config warnings
/// (`--exclude-tools BogusTool`, unknown `compact.stages`) exit with code 2.
#[test]
fn strict_config_catches_late_app_ready_plugin_warnings_in_tui_and_plain() {
    // 1. Full PTY TUI with `--strict-config --exclude-tools BogusTool` exits with code 2.
    let mut p_tui = MareCmd::new()
        .faux(json!([]))
        .args(["--strict-config", "--exclude-tools", "BogusTool"])
        .no_term_probe()
        .pty(100, 30);
    let tui_code = p_tui.wait_exit_code(WAIT_SECS);
    let tui_out = p_tui.text();
    assert_eq!(tui_code, Some(2), "TUI --strict-config --exclude-tools BogusTool must exit 2; output: {tui_out:?}");
    assert!(
        tui_out.contains("--strict-config") && tui_out.contains("BogusTool"),
        "TUI --strict-config must report late BogusTool warning: {tui_out:?}"
    );

    // 2. `TERM=dumb` plain mode with `--strict-config --exclude-tools BogusTool` exits with code 2.
    let mut p_dumb = MareCmd::new()
        .faux(json!([]))
        .args(["--strict-config", "--exclude-tools", "BogusTool"])
        .env("TERM", "dumb")
        .no_term_probe()
        .pty(100, 30);
    let dumb_code = p_dumb.wait_exit_code(WAIT_SECS);
    let dumb_out = p_dumb.text();
    assert_eq!(
        dumb_code,
        Some(2),
        "TERM=dumb --strict-config --exclude-tools BogusTool must exit 2; output: {dumb_out:?}"
    );
    assert!(
        dumb_out.contains("--strict-config") && dumb_out.contains("BogusTool"),
        "TERM=dumb --strict-config must report late BogusTool warning: {dumb_out:?}"
    );

    // 3. `TERM=dumb` plain mode with `--strict-config` and unknown `compact.stages` exits with code 2.
    let mut p_compact = MareCmd::new()
        .faux(json!([]))
        .init_tail("mare.plugin('compact', { stages = { 'bogus_stage' } })\n")
        .arg("--strict-config")
        .env("TERM", "dumb")
        .no_term_probe()
        .pty(100, 30);
    let compact_code = p_compact.wait_exit_code(WAIT_SECS);
    let compact_out = p_compact.text();
    assert_eq!(
        compact_code,
        Some(2),
        "TERM=dumb --strict-config with unknown compact.stages must exit 2; output: {compact_out:?}"
    );
    assert!(
        compact_out.contains("--strict-config") && compact_out.contains("bogus_stage"),
        "TERM=dumb --strict-config must report late compact.stages warning: {compact_out:?}"
    );
}

/// Issue #1018: `--strict-config` in TUI and `TERM=dumb` plain modes must enforce strict checks
/// on project config warnings AND project config errors after choosing "Trust and load".
#[test]
fn strict_config_rejects_project_config_warnings_and_errors_after_trust_in_tui_and_plain() {
    // 1. Full PTY TUI: untrusted project with `.mare/init.lua` config warning; choosing "Trust and load"
    //    must exit 2 under `--strict-config`.
    let p_warn = MareCmd::new().faux(json!([])).arg("--strict-config").no_term_probe();
    std::fs::create_dir_all(p_warn.work_path().join(".mare")).unwrap();
    std::fs::write(p_warn.work_path().join(".mare/init.lua"), "mare.setup { bogus_proj_opt = 1 }\n").unwrap();
    let mut p_warn = p_warn.pty(100, 30);
    p_warn.wait_screen("trust dialog opens", |s| s.contains("Trust this folder?"));
    // "Trust and load" is item 0 (1 of 4); default selection is "Not now" (4 of 4). Down wraps to 1 of 4.
    p_warn.send(b"\x1b[B");
    p_warn.wait_screen("Trust and load highlighted", |s| s.contains("1 of 4"));
    p_warn.send(b"\r");
    let warn_code = p_warn.wait_exit_code(15);
    let warn_out = p_warn.text();
    assert_eq!(
        warn_code,
        Some(2),
        "TUI --strict-config must exit 2 on project config warning after Trust and load; output: {warn_out:?}"
    );
    assert!(
        warn_out.contains("--strict-config") && warn_out.contains("bogus_proj_opt"),
        "TUI --strict-config must report project config warning: {warn_out:?}"
    );

    // 2. Full PTY TUI: untrusted project with `.mare/init.lua` runtime error; choosing "Trust and load"
    //    must exit 2 under `--strict-config` instead of entering StartupBlocked.
    let p_err = MareCmd::new().faux(json!([])).arg("--strict-config").no_term_probe();
    std::fs::create_dir_all(p_err.work_path().join(".mare")).unwrap();
    std::fs::write(p_err.work_path().join(".mare/init.lua"), "error('BROKEN_PROJECT_INIT')\n").unwrap();
    let mut p_err = p_err.pty(100, 30);
    p_err.wait_screen("trust dialog opens", |s| s.contains("Trust this folder?"));
    p_err.send(b"\x1b[B");
    p_err.wait_screen("Trust and load highlighted", |s| s.contains("1 of 4"));
    p_err.send(b"\r");
    let err_code = p_err.wait_exit_code(15);
    let err_out = p_err.text();
    assert_eq!(
        err_code,
        Some(2),
        "TUI --strict-config must exit 2 on project init error after Trust and load; output: {err_out:?}"
    );
    assert!(err_out.contains("BROKEN_PROJECT_INIT"), "TUI --strict-config must report project init error: {err_out:?}");

    // 3. `TERM=dumb` plain mode: untrusted project with `.mare/init.lua` config warning; choosing "1"
    //    ("Trust and load") must exit 2 under `--strict-config`.
    let p_dumb = MareCmd::new().faux(json!([])).arg("--strict-config").env("TERM", "dumb").no_term_probe();
    std::fs::create_dir_all(p_dumb.work_path().join(".mare")).unwrap();
    std::fs::write(p_dumb.work_path().join(".mare/init.lua"), "mare.setup { bogus_dumb_opt = 1 }\n").unwrap();
    let mut p_dumb = p_dumb.pty(100, 30);
    p_dumb.wait_text("plain trust prompt opens", |s| s.contains("Trust this folder?"));
    p_dumb.send(b"1\r");
    let dumb_code = p_dumb.wait_exit_code(15);
    let dumb_out = p_dumb.text();
    assert_eq!(
        dumb_code,
        Some(2),
        "TERM=dumb --strict-config must exit 2 on project config warning after Trust and load; output: {dumb_out:?}"
    );
    assert!(
        dumb_out.contains("--strict-config") && dumb_out.contains("bogus_dumb_opt"),
        "TERM=dumb --strict-config must report project config warning: {dumb_out:?}"
    );
}

/// Invalid `--effort` is a CLI usage error in both full PTY TUI and `TERM=dumb` plain TUI even
/// without `--strict-config`, and must not emit unrelated non-strict config warnings to stderr.
#[test]
fn invalid_cli_effort_refuses_tui_and_plain_startup_without_strict_config() {
    // 1. Full PTY TUI without `--strict-config`: exits 2 on invalid `--effort bogus` without
    //    entering the main UI or printing unrelated non-strict config warnings.
    let mut p_tui = MareCmd::new()
        .faux(json!([]))
        .init_tail("mare.o.scrol_lines = 5\n")
        .args(["--effort", "bogus"])
        .no_term_probe()
        .pty(100, 30);
    let tui_code = p_tui.wait_exit_code(15);
    let tui_out = p_tui.text();
    assert_eq!(tui_code, Some(2), "TUI invalid --effort must exit 2; output: {tui_out:?}");
    assert!(tui_out.contains("unknown effort \"bogus\""), "TUI must report invalid effort: {tui_out:?}");
    assert!(!tui_out.contains("Ask mare anything"), "main UI must not start on invalid --effort: {tui_out:?}");
    assert!(
        !tui_out.contains("scrol_lines"),
        "non-strict config warnings must not be emitted to TUI stderr: {tui_out:?}"
    );

    // 2. Plain mode (`TERM=dumb`) without `--strict-config`: exits 2 on invalid `--effort bogus`.
    let mut p_dumb = MareCmd::new()
        .faux(json!([]))
        .init_tail("mare.o.scrol_lines = 5\n")
        .args(["--effort", "bogus"])
        .env("TERM", "dumb")
        .no_term_probe()
        .pty(100, 30);
    let dumb_code = p_dumb.wait_exit_code(15);
    let dumb_out = p_dumb.text();
    assert_eq!(dumb_code, Some(2), "TERM=dumb invalid --effort must exit 2; output: {dumb_out:?}");
    assert!(dumb_out.contains("unknown effort \"bogus\""), "TERM=dumb must report invalid effort: {dumb_out:?}");
    assert!(
        !dumb_out.contains("scrol_lines"),
        "non-strict config warnings must not be emitted in plain mode: {dumb_out:?}"
    );

    // 3. Plain mode (`TERM=dumb`) with no model configured (`L:current() == nil`) also exits 2.
    let mut p_dumb_nil =
        MareCmd::new().no_init().args(["--effort", "bogus"]).env("TERM", "dumb").no_term_probe().pty(100, 30);
    let dumb_nil_code = p_dumb_nil.wait_exit_code(15);
    let dumb_nil_out = p_dumb_nil.text();
    assert_eq!(
        dumb_nil_code,
        Some(2),
        "TERM=dumb invalid --effort with nil current model must exit 2; output: {dumb_nil_out:?}"
    );
    assert!(
        dumb_nil_out.contains("unknown effort \"bogus\""),
        "TERM=dumb with nil current model must report invalid effort: {dumb_nil_out:?}"
    );
}

/// `--profile-startup --strict-config` must still enforce strict configuration checks and exit
/// with code 2 even when a missing package triggers the first-frame install path.
#[test]
fn profile_startup_enforces_strict_config_even_when_installing_packages() {
    let pkg_repo = tempfile::tempdir().unwrap();
    let plugins_dir = pkg_repo.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(plugins_dir.join("noop.lua"), "return { name = 'noop-pkg', apply = function() end }\n").unwrap();
    let git_ok = |args: &[&str]| {
        let out = fixture_git(pkg_repo.path()).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    };
    git_ok(&["init", "-b", "main"]);
    git_ok(&["config", "user.email", "test@example.com"]);
    git_ok(&["config", "user.name", "Test"]);
    git_ok(&["add", "."]);
    git_ok(&["commit", "-m", "init"]);

    let repo_url = format!("file://{}", pkg_repo.path().display());
    let init_tail = format!("mare.o.scrol_lines = 5\nmare.plugins.add {{ {repo_url:?} }}\n");
    let mut p = MareCmd::new()
        .faux(json!([]))
        .init_tail(&init_tail)
        .args(["--profile-startup", "--strict-config"])
        .no_term_probe()
        .pty(100, 30);
    let code = p.wait_exit_code(20);
    let out = p.text();
    assert_eq!(code, Some(2), "--profile-startup --strict-config must exit with code 2; output: {out:?}");
    assert!(
        out.contains("--strict-config") && out.contains("scrol_lines"),
        "--profile-startup --strict-config must report the config warning: {out:?}"
    );
}

/// Missing-package startup install screen must release boot_events so the main TUI still runs
/// terminal capability probing (OSC 11 / Kitty keyboard / CPR / DA1) and preserves focus state.
#[cfg(unix)]
#[test]
fn missing_package_install_screen_still_runs_terminal_probe_and_tracks_focus() {
    let pkg_repo = tempfile::tempdir().unwrap();
    let plugins_dir = pkg_repo.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(plugins_dir.join("noop.lua"), "return { name = 'noop-pkg', apply = function() end }\n").unwrap();
    let git_ok = |args: &[&str]| {
        let out = fixture_git(pkg_repo.path()).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    };
    git_ok(&["init", "-b", "main"]);
    git_ok(&["config", "user.email", "test@example.com"]);
    git_ok(&["config", "user.name", "Test"]);
    git_ok(&["add", "."]);
    git_ok(&["commit", "-m", "init"]);

    let repo_url = format!("file://{}", pkg_repo.path().display());
    let init_tail = format!("mare.plugins.add {{ {repo_url:?} }}\n");
    // Do NOT set no_term_probe(): verify the post-first-frame probe still executes after install.
    let mut p = MareCmd::new().faux(json!([])).init_tail(&init_tail).pty(100, 30);
    // Wait for the probe's DA1 fence (`CSI c`), then reply with Kitty keyboard + CPR + DA1.
    p.wait_text("terminal capability probe query after install screen", |s| s.contains("\x1b[c"));
    p.send(b"\x1b[?1u\x1b[1;1R\x1b[?62;4c");
    p.wait_text("main UI with kitty keyboard enabled", |s| s.contains("Ask mare anything") && s.contains("\x1b[>5u"));
    p.send(b"\x04");
    p.wait_exit(15);
}

/// Resizing the terminal while the startup config-error dialog is open must propagate to the
/// main TUI when the user selects Continue.
#[cfg(unix)]
#[test]
fn config_error_dialog_resize_propagates_to_main_ui() {
    let mut p = start_pty(json!([]), false, "", "\nerror('BROKEN resize check')\n", &[]);
    p.wait_text("config error dialog", |s| s.contains("Config error") && s.contains("BROKEN resize check"));
    p.resize(64, 20);
    // Wait until the dialog itself has processed SIGWINCH and redrawn at width 64 before pressing `3`.
    p.wait_text("dialog redrawn at width 64", |s| s.contains(&format!("╰{}╯", "─".repeat(62))));
    // Select `3. Continue`.
    p.send(b"3");
    p.wait_text("main UI", |s| s.contains("Ask mare anything"));
    p.prompt(
        "/lua print('DIM=' .. mare.ui.width() .. 'x' .. mare.ui.height())",
        "updated dimensions after config error dialog",
        |s| s.contains("DIM=64x20"),
    );
    p.send(b"\x04");
    p.wait_exit(15);
}

/// Multiline bracketed paste and FocusOut buffered during the startup probe window must replay
/// as `Event::Paste` / `Event::FocusOut` (kept in the editor, never submitted line-by-line).
#[cfg(unix)]
#[test]
fn startup_probe_buffered_bracketed_paste_is_not_submitted_line_by_line() {
    let init_tail =
        "mare.on('ui/background', function() mare.ui.print('PROBE_FOCUSED=' .. tostring(mare.ui.focused())) end)\n";
    let mut p = MareCmd::new().faux(json!([{ "text": "UNEXPECTED_MODEL_REPLY" }])).init_tail(init_tail).pty(100, 30);
    p.wait_text("startup probe query", |s| s.contains("\x1b[c"));
    // Send OSC 11 + a multiline bracketed paste + FocusOut right before the DA1 fence.
    // `ui/background` runs right after the buffered events replay (before any keyboard input
    // arrives to infer focus), proving FocusOut was preserved from the startup probe.
    p.send(b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\\x1b[200~pasted alpha\rpasted beta\x1b[201~\x1b[O\x1b[?62;4c");
    p.wait_text("main UI with pasted content and preserved FocusOut", |s| {
        s.contains("pasted alpha") && s.contains("pasted beta") && s.contains("PROBE_FOCUSED=false")
    });
    // Give the host a brief moment to prove no turn was submitted.
    // sleep-ok: negative check verifying the pasted newline did not trigger an agent turn
    std::thread::sleep(Duration::from_millis(250));
    let out = p.text();
    assert!(
        !out.contains("UNEXPECTED_MODEL_REPLY"),
        "multiline paste during startup probe must not submit to the model: {}",
        tail(&out, 1200)
    );
    // Subsequent keyboard input clears the editor and proves focus back to true.
    p.send(b"\x03");
    p.wait_text("cleared editor", |s| s.contains("Ask mare anything"));
    p.send(b"/lua print('AFTER_KEY_FOCUSED=' .. tostring(mare.ui.focused()))\r");
    p.wait_text("keyboard input restores focus", |s| s.contains("AFTER_KEY_FOCUSED=true"));
    p.send(b"\x04");
    p.wait_exit(15);
}

/// Terminal capability replies that arrive AFTER the 250ms startup probe timeout (slow SSH/VPN)
/// must be routed in-band instead of dropped: enabling kitty keyboard, cursor anchor, and light theme.
#[cfg(unix)]
#[test]
fn late_terminal_probe_replies_after_timeout_are_applied_in_band() {
    let mut p = MareCmd::new().faux(json!([])).args(["--no-alt-screen"]).pty(100, 30);
    p.wait_text("startup probe query", |s| s.contains("\x1b[c"));
    // Let the 250ms startup probe time out so the main loop's tty::Events reader is active.
    p.wait_text("main UI ready after probe timeout", |s| s.contains("Ask mare anything"));
    // sleep-ok: ensure the 250ms read_probe budget has definitely elapsed and tty::Events owns stdin
    std::thread::sleep(Duration::from_millis(350));
    // Now deliver late replies: kitty keyboard flags, cursor position report, OSC 11 light bg, DA1.
    p.send(b"\x1b[?1u\x1b[12;1R\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[?62;4c");
    p.wait_text("kitty keyboard enabled from late reply", |s| s.contains("\x1b[>5u"));
    p.send(
        b"/lua local c = mare.ui.caps(); print('LATE=' .. tostring(c.kitty_keyboard) .. ',' .. tostring(c.position_known))\r",
    );
    p.wait_text("caps updated from late replies", |s| s.contains("LATE=true,true"));
    p.send(b"\x04");
    p.wait_exit(15);
}

/// UTF-8 characters and Super shortcuts are decoded through the real PTY input path; Super is
/// dispatched to its binding and never appended to the editor text.
#[cfg(unix)]
#[test]
fn terminal_decoder_keeps_utf8_text_and_routes_super_shortcut() {
    let init_tail = "mare.keymap.set('global', '<D-k>', function() mare.ui.print('PTY_SUPER_K') end, { desc = 'PTY Super test' })\n";
    let mut p = MareCmd::new().faux(json!([])).init_tail(init_tail).pty(100, 30);
    p.wait_text("terminal capability probe query", |s| s.contains("\x1b[c"));
    p.send(b"\x1b[?1u\x1b[1;1R\x1b[?62;4c");
    p.wait_text("main UI with Kitty keyboard enabled", |s| s.contains("Ask mare anything") && s.contains("\x1b[>5u"));

    p.send("ø".as_bytes());
    p.wait_text("ordinary UTF-8 reaches the editor", |s| screen(s).contains('ø'));
    p.send(b"\x1b[107;9u"); // Kitty CSI-u: `k` with Super
    p.wait_text("UTF-8 text and the Super binding", |s| {
        let current = screen(s);
        current.contains('ø') && current.contains("PTY_SUPER_K")
    });
    let current = screen(&p.text());
    assert!(current.contains('ø'), "ordinary UTF-8 must reach the editor: {current:?}");
    assert!(current.contains("PTY_SUPER_K"), "decoded Super+k binding must run: {current:?}");
    assert!(!current.contains("øk"), "Super+k must not be inserted as text: {current:?}");

    p.send(b"\x03");
    p.wait_text("editor cleared", |s| !screen(s).contains('ø'));
    p.send(b"\x04");
    p.wait_exit(15);
}

/// Pressing Ctrl+G must pause `mare-input` before handing off the tty so the external editor
/// receives every byte typed (including Enter) without mare stealing keystrokes or submitting the
/// edited prompt on return.
#[cfg(unix)]
#[test]
fn external_editor_ctrl_g_receives_all_keystrokes_without_stealing() {
    let dir = tempfile::tempdir().unwrap();
    let editor_script = dir.path().join("editor.sh");
    let log_path = dir.path().join("edlog");
    std::fs::write(
        &editor_script,
        "#!/bin/sh\nstty raw -echo\nprintf 'ED_READY'\ndd bs=1 count=7 2>/dev/null > \"$EDLOG\"\nstty sane\nprintf 'edited-no-steal\\n' > \"$1\"\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&editor_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let editor = editor_script.to_string_lossy().into_owned();
    let log_env = log_path.to_string_lossy().into_owned();
    let mut p = start_pty(
        json!([{ "text": "UNEXPECTED_SUBMIT_REPLY" }]),
        false,
        "",
        "",
        &[("EDITOR", editor.clone()), ("VISUAL", editor), ("EDLOG", log_env)],
    );
    p.wait_text("the input box", |s| s.contains(INPUT_BOX));

    // Repeat 3 times in the same session to catch intermittent reader-thread races.
    for round in 0..3 {
        let _ = std::fs::remove_file(&log_path);
        let before_ready = p.text().matches("ED_READY").count();
        p.send(b"\x07"); // Ctrl+G
        p.wait_text("external editor ready", |s| s.matches("ED_READY").count() > before_ready);
        // Send 7 bytes (`abcdef\r`) one-by-one with short gaps so any live reader thread would steal one.
        for &b in b"abcdef\r" {
            p.send(&[b]);
            // sleep-ok: inter-keystroke pacing inside external editor to expose tty read contention
            std::thread::sleep(Duration::from_millis(40));
        }
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(got) = std::fs::read(&log_path)
                && got.len() == 7
            {
                assert_eq!(got, b"abcdef\r", "round {round}: external editor lost or corrupted keystrokes");
                break;
            }
            assert!(
                Instant::now() < end,
                "round {round}: external editor never received all 7 bytes (got={:?}); output: {:?}",
                std::fs::read(&log_path).ok(),
                tail(&p.text(), 800)
            );
            // sleep-ok: poll editor output file until all 7 bytes are written or deadline expires
            std::thread::sleep(Duration::from_millis(20));
        }
        p.wait_screen("edited text restored into mare editor", |s| s.contains("edited-no-steal"));
    }

    // Confirm the trailing `\r` sent to the editor was never stolen to submit a prompt.
    // sleep-ok: negative check confirming no prompt submission occurred after external editor exit
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        !p.text().contains("UNEXPECTED_SUBMIT_REPLY"),
        "Enter typed inside external editor leaked into mare and submitted the prompt: {}",
        tail(&p.text(), 1000)
    );
    // Clear editor and quit cleanly.
    p.send(b"\x03");
    p.wait_screen("editor cleared", |s| !s.contains("edited-no-steal"));
    p.send(b"\x04");
    p.wait_exit(15);
}

/// Pressing Ctrl+C while a cooked-mode external editor (e.g. `code --wait`) owns the terminal
/// must interrupt the editor and return to mare instead of exiting mare with SIGINT.
#[cfg(unix)]
#[test]
fn cooked_external_editor_sigint_cancels_editor_without_exiting_mare() {
    let dir = tempfile::tempdir().unwrap();
    let editor_script = dir.path().join("cooked-editor.sh");
    std::fs::write(&editor_script, "#!/bin/sh\nprintf 'COOKED_ED_READY'\nexec sleep 60\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&editor_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let editor = editor_script.to_string_lossy().into_owned();
    let mut p = start_pty(json!([]), false, "", "", &[("EDITOR", editor.clone()), ("VISUAL", editor)]);
    p.wait_text("the input box", |s| s.contains(INPUT_BOX));

    p.send(b"\x07"); // Ctrl+G
    p.wait_text("cooked external editor ready", |s| s.contains("COOKED_ED_READY"));
    // Ctrl+C in cooked mode delivers SIGINT to the foreground process group (editor + mare).
    p.send(b"\x03");
    p.wait_screen("warning notice after interrupted editor", |s| s.contains("exited with"));
    assert!(p.running(), "Ctrl+C during cooked-mode external editor must not exit mare");

    // Verify mare remains responsive and interactive after editor SIGINT.
    p.send(b"/lua print('ALIVE_AFTER_COOKED_SIGINT')\r");
    p.wait_text("mare stays interactive after editor SIGINT", |s| s.contains("ALIVE_AFTER_COOKED_SIGINT"));
    p.send(b"\x04");
    p.wait_exit(15);
}

/// Receiving `SIGTSTP` (e.g. Ctrl+Z in a job-control shell) while a cooked-mode external editor
/// owns the terminal must suspend mare alongside the editor instead of hanging the foreground job,
/// and `SIGCONT` (`fg`) must resume waiting on the editor until it exits and returns the draft.
#[cfg(unix)]
#[test]
fn cooked_external_editor_sigtstp_suspends_and_resumes_editor_cleanly() {
    use std::fs::File;
    use std::io::{Read as _, Write as _};
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let release_file = dir.path().join("release");
    let editor_script = dir.path().join("cooked-tstp-editor.sh");
    std::fs::write(
        &editor_script,
        format!(
            "#!/bin/sh\nprintf 'COOKED_TSTP_READY'\nwhile [ ! -f \"{}\" ]; do sleep 0.02; done\nprintf 'resumed-editor-draft\\n' > \"$1\"\n",
            release_file.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&editor_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: openpty initializes both descriptors from a valid winsize pointer.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::addr_of_mut!(size),
            )
        },
        0
    );
    // SAFETY: openpty returned two owned descriptors.
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: fd is valid; mark close-on-exec so only duplicated stdio fds cross exec.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
    }

    let editor = editor_script.to_string_lossy().into_owned();
    let mut cmd = crate::common::mare_cmd();
    for (k, _) in std::env::vars_os() {
        if (k.to_string_lossy().starts_with("MARE_") && k != "MARE_TEST_OFFLINE")
            || matches!(k.to_str(), Some("GIT_DIR" | "GIT_WORK_TREE" | "GIT_INDEX_FILE"))
        {
            cmd.env_remove(k);
        }
    }
    cmd.args(["--model", "faux/echo", "--no-session", "--no-trust", "--set", "plugins.onboarding.plugins=false"])
        .current_dir(&work)
        .env("MARE_HOME", &home)
        .env("MARE_NO_TERM_PROBE", "1")
        .env("MARE_TERMINAL_CAPS", r#"[{"caps":{"screen_reader":false,"prefers_reduced_motion":false}}]"#)
        .env("TERM", "xterm-256color")
        .env("EDITOR", &editor)
        .env("VISUAL", &editor)
        // Non-orphaned child process group (like a job-control shell) so SIG_DFL SIGTSTP stops it.
        .process_group(0)
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave.try_clone().unwrap()));
    // SAFETY: resetting SIGTSTP to SIG_DFL is async-signal-safe in pre_exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::signal(libc::SIGTSTP, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = ChildGuard(cmd.spawn().unwrap());
    drop(cmd);
    let mare_pid = child.0.id() as libc::pid_t;

    let read_some = |master: &mut File, out: &mut Vec<u8>| {
        let mut pfd = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: pfd points to one valid descriptor.
        if unsafe { libc::poll(&mut pfd, 1, 25) } > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let mut buf = [0u8; 8192];
            if let Ok(n) = master.read(&mut buf) {
                out.extend_from_slice(&buf[..n]);
            }
        }
    };

    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !String::from_utf8_lossy(&out).contains(INPUT_BOX) {
        assert!(Instant::now() < deadline, "timed out waiting for input box: {}", String::from_utf8_lossy(&out));
        read_some(&mut master, &mut out);
    }

    // Open cooked external editor via Ctrl+G.
    master.write_all(b"\x07").unwrap();
    master.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !String::from_utf8_lossy(&out).contains("COOKED_TSTP_READY") {
        assert!(Instant::now() < deadline, "timed out waiting for editor ready: {}", String::from_utf8_lossy(&out));
        read_some(&mut master, &mut out);
    }

    // Deliver SIGTSTP to the foreground process group (mare + cooked editor), as Ctrl+Z does.
    // SAFETY: mare_pid is the live process group leader created by `process_group(0)`.
    assert_eq!(unsafe { libc::kill(-mare_pid, libc::SIGTSTP) }, 0);
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    let mut stopped = false;
    while Instant::now() < stop_deadline {
        let mut status: libc::c_int = 0;
        // SAFETY: mare_pid is our direct child process.
        let rc = unsafe { libc::waitpid(mare_pid, &mut status, libc::WUNTRACED | libc::WNOHANG) };
        if rc == mare_pid && libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGTSTP {
            stopped = true;
            break;
        }
        read_some(&mut master, &mut out);
    }
    assert!(stopped, "mare must stop on SIGTSTP while cooked external editor is open");

    // Resume the whole process group (as `fg` does) and let the editor save and exit.
    // SAFETY: -mare_pid is our stopped child process group.
    assert_eq!(unsafe { libc::kill(-mare_pid, libc::SIGCONT) }, 0);
    std::fs::write(&release_file, "go").unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    while !String::from_utf8_lossy(&out).contains("resumed-editor-draft") {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for edited draft after SIGCONT: {}",
            String::from_utf8_lossy(&out)
        );
        read_some(&mut master, &mut out);
    }

    // Clear draft and exit cleanly.
    master.write_all(b"\x03\x04").unwrap();
    master.flush().unwrap();
    let exit_deadline = Instant::now() + Duration::from_secs(15);
    let mut exited = false;
    while Instant::now() < exit_deadline {
        if child.0.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        read_some(&mut master, &mut out);
    }
    assert!(exited, "mare did not exit cleanly after resuming from editor SIGTSTP");
}

/// Receiving SIGTERM while a raw-mode, alt-screen external editor is open must terminate the
/// editor, exit its alt screen, and restore cooked terminal modes (`icanon`, `echo`) on exit.
#[cfg(unix)]
#[test]
fn sigterm_while_raw_external_editor_is_open_restores_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let editor_script = dir.path().join("raw-alt-editor.sh");
    let mare_pid_file = dir.path().join("mare.pid");
    // Enter raw mode + alt screen and ignore SIGTERM so mare must escalate to SIGKILL and restore
    // the terminal itself (worst-case stuck raw-mode editor).
    std::fs::write(
        &editor_script,
        "#!/bin/sh\necho \"$PPID\" > \"$MAREPID\"\nstty raw -echo\nprintf '\\033[?1049hRAW_ALT_READY'\nexec python3 -c 'import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(30)'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&editor_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let editor = editor_script.to_string_lossy().into_owned();
    let mare_pid_env = mare_pid_file.to_string_lossy().into_owned();
    let mut p = start_pty(
        json!([]),
        true,
        "",
        "",
        &[("EDITOR", editor.clone()), ("VISUAL", editor), ("MAREPID", mare_pid_env)],
    );
    p.wait_text("the input box", |s| s.contains(INPUT_BOX));

    p.send(b"\x07"); // Ctrl+G
    p.wait_text("raw alt-screen editor ready", |s| s.contains("RAW_ALT_READY"));
    let mare_pid: libc::pid_t =
        std::fs::read_to_string(&mare_pid_file).expect("editor wrote mare pid").trim().parse().expect("valid mare pid");
    // SAFETY: mare_pid is the live child mare process spawned inside our PTY test.
    assert_eq!(unsafe { libc::kill(mare_pid, libc::SIGTERM) }, 0);
    p.wait_exit(15);

    let end = Instant::now() + Duration::from_secs(WAIT_SECS);
    while !stty_file(p.home_path()).exists() && Instant::now() < end {
        // sleep-ok: polls for the stty file written by the wrapper shell after mare exits
        std::thread::sleep(Duration::from_millis(20));
    }
    let stty = std::fs::read_to_string(stty_file(p.home_path())).unwrap_or_default();
    let flags: Vec<&str> = stty.split_whitespace().collect();
    assert!(
        flags.contains(&"icanon") && flags.contains(&"echo"),
        "tty left in raw mode after SIGTERM during raw external editor: {stty}"
    );
    let out = p.text();
    let after_ready = out.split("RAW_ALT_READY").nth(1).unwrap_or("");
    assert!(
        after_ready.contains("\x1b[?1049l") && after_ready.contains("\x1b[?25h"),
        "terminal must leave alt screen and show cursor when exiting during raw editor: {after_ready:?}"
    );
}

/// Rapid single-write PTY bursts must never transpose characters across `mare-input` and the
/// main event loop, including slash commands and `/exit`.
#[cfg(unix)]
#[test]
fn rapid_pty_burst_input_preserves_character_order() {
    let script = json!([
        { "text": "burst-reply-1" },
        { "text": "burst-reply-2" },
        { "text": "burst-reply-3" },
        { "text": "burst-reply-4" }
    ]);
    let mut p = start_pty(script, false, "", "", &[]);
    p.wait_text("the input box", |s| s.contains(INPUT_BOX));
    // Ensure startup has settled before sending raw single-write bursts (`INPUT_BOX` renders on
    // the first frame while `app.startup.starting == true` and Enter is still ignored).
    p.prompt("/lua print('BURST_' .. 'READY')", "startup settled", |s| s.contains("BURST_READY"));

    for (idx, prompt) in
        ["first pty burst prompt", "second pty burst prompt", "third pty burst prompt", "fourth pty burst prompt"]
            .iter()
            .enumerate()
    {
        let marker = format!("BURST_OK_{idx}");
        let cmd = format!("/lua print('BURST_' .. 'OK_' .. {idx})\r");
        p.send(cmd.as_bytes());
        p.wait_text("slash command burst echoed in order", |s| s.contains(&marker));

        let line = format!("{prompt}\r");
        let reply = format!("burst-reply-{}", idx + 1);
        p.send(line.as_bytes());
        p.wait_screen("prompt burst answered and settled", |s| s.contains(&reply) && s.contains("Ask mare anything"));
        let rendered = screen(&p.text());
        assert!(
            rendered.contains(prompt),
            "burst prompt {idx} was corrupted on screen (expected {prompt:?}):\n{rendered}"
        );
    }

    p.send(b"/exit\r");
    p.wait_exit(15);
}

/// Issue #176: after Ctrl+Z (SIGTSTP) and resuming in the foreground (SIGCONT), Mare should
/// re-query the terminal background (OSC 11) so `flavor = "auto"` updates when the terminal
/// switched between dark and light while suspended.
#[cfg(unix)]
#[test]
fn resume_from_sigtstp_requeries_terminal_background() {
    use std::fs::File;
    use std::io::{Read as _, Write as _};
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    let bg_log = dir.path().join("bg.log");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(
        home.join("config/init.lua"),
        r#"
local log_path = os.getenv("MARE_REPRO_BG_LOG")
local function append(line)
    local f = io.open(log_path, "a")
    if f then
        f:write(line .. "\n")
        f:close()
    end
end
mare.on("ui/background", function(ev)
    append(string.format("bg:%s:%d,%d,%d", tostring(ev.dark), ev.r, ev.g, ev.b))
end)
mare.on("ui/resume", function()
    append("resumed")
end)
"#,
    )
    .unwrap();

    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: openpty initializes both descriptors from a valid winsize pointer.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::addr_of_mut!(size),
            )
        },
        0
    );
    // SAFETY: openpty returned two owned descriptors.
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: fd is valid; mark close-on-exec so only duplicated stdio fds cross exec.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
    }

    let mut cmd = crate::common::mare_cmd();
    for (k, _) in std::env::vars_os() {
        if (k.to_string_lossy().starts_with("MARE_") && k != "MARE_TEST_OFFLINE")
            || matches!(k.to_str(), Some("GIT_DIR" | "GIT_WORK_TREE" | "GIT_INDEX_FILE"))
        {
            cmd.env_remove(k);
        }
    }
    cmd.args([
        "--model",
        "faux/echo",
        "--no-session",
        "--no-trust",
        "--set",
        "plugins.onboarding.plugins=false",
        "--set",
        "flavor=auto",
    ])
    .current_dir(&work)
    .env("MARE_HOME", &home)
    .env("MARE_REPRO_BG_LOG", &bg_log)
    .env("MARE_TERMINAL_CAPS", r#"[{"caps":{"screen_reader":false,"prefers_reduced_motion":false}}]"#)
    .env("TERM", "xterm-256color")
    .process_group(0)
    .stdin(Stdio::from(slave.try_clone().unwrap()))
    .stdout(Stdio::from(slave.try_clone().unwrap()))
    .stderr(Stdio::from(slave.try_clone().unwrap()));
    // SAFETY: resetting SIGTSTP to SIG_DFL is async-signal-safe in pre_exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::signal(libc::SIGTSTP, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let child = ChildGuard(cmd.spawn().unwrap());
    drop(cmd);
    let mare_pid = child.0.id() as libc::pid_t;

    let read_some = |master: &mut File, out: &mut Vec<u8>| {
        let mut pfd = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: pfd points to one valid descriptor.
        if unsafe { libc::poll(&mut pfd, 1, 25) } > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let mut buf = [0u8; 8192];
            if let Ok(n) = master.read(&mut buf) {
                out.extend_from_slice(&buf[..n]);
            }
        }
    };

    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !String::from_utf8_lossy(&out).contains("\x1b]11;?") {
        assert!(Instant::now() < deadline, "timed out waiting for startup OSC 11 query");
        read_some(&mut master, &mut out);
    }

    // Answer startup probe with a dark terminal background and DA1 fence.
    master.write_all(b"\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[?62;22c").unwrap();
    master.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    while !String::from_utf8_lossy(&out).contains(INPUT_BOX)
        || !std::fs::read_to_string(&bg_log).unwrap_or_default().contains("bg:true:0,0,0")
    {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for startup dark theme; log={:?}",
            std::fs::read_to_string(&bg_log).ok()
        );
        read_some(&mut master, &mut out);
    }

    // Suspend mare with Ctrl+Z.
    let before_suspend = out.len();
    master.write_all(b"\x1a").unwrap();
    master.flush().unwrap();
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    let mut stopped = false;
    while Instant::now() < stop_deadline {
        let mut status: libc::c_int = 0;
        // SAFETY: mare_pid is our direct child process.
        let rc = unsafe { libc::waitpid(mare_pid, &mut status, libc::WUNTRACED | libc::WNOHANG) };
        if rc == mare_pid && libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGTSTP {
            stopped = true;
            break;
        }
        read_some(&mut master, &mut out);
    }
    assert!(stopped, "mare did not stop on Ctrl+Z");

    // Resume mare in the foreground (`fg` / SIGCONT) after the terminal switched to light mode.
    // SAFETY: -mare_pid is our stopped child process group.
    assert_eq!(unsafe { libc::kill(-mare_pid, libc::SIGCONT) }, 0);
    let resume_deadline = Instant::now() + Duration::from_secs(15);
    while !std::fs::read_to_string(&bg_log).unwrap_or_default().contains("resumed") {
        assert!(
            Instant::now() < resume_deadline,
            "timed out waiting for ui/resume; log={:?}",
            std::fs::read_to_string(&bg_log).ok()
        );
        read_some(&mut master, &mut out);
    }
    // Also deliver FocusIn in case focus-triggered probing would fire.
    master.write_all(b"\x1b[I").unwrap();
    master.flush().unwrap();

    // Wait briefly for a post-resume OSC 11 query; if one arrives, reply with a light background.
    let probe_deadline = Instant::now() + Duration::from_millis(600);
    let mut saw_resume_osc11 = false;
    while Instant::now() < probe_deadline {
        read_some(&mut master, &mut out);
        if String::from_utf8_lossy(&out[before_suspend..]).contains("\x1b]11;?") {
            saw_resume_osc11 = true;
            master.write_all(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\").unwrap();
            master.flush().unwrap();
            break;
        }
    }
    if saw_resume_osc11 {
        let light_deadline = Instant::now() + Duration::from_secs(5);
        while !std::fs::read_to_string(&bg_log).unwrap_or_default().contains("bg:false:255,255,255")
            && Instant::now() < light_deadline
        {
            read_some(&mut master, &mut out);
        }
    }

    let log_contents = std::fs::read_to_string(&bg_log).unwrap_or_default();
    assert!(
        saw_resume_osc11 && log_contents.contains("bg:false:255,255,255"),
        "expected OSC 11 re-query and light ui/background after resume; saw_resume_osc11={saw_resume_osc11}, log={log_contents:?}"
    );
}

/// Issue #176: explicit `flavor=dark` must suppress post-resume OSC 11 queries.
#[cfg(unix)]
#[test]
fn resume_from_sigtstp_skips_osc11_when_flavor_is_explicit() {
    use std::fs::File;
    use std::io::{Read as _, Write as _};
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    let bg_log = dir.path().join("bg.log");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(
        home.join("config/init.lua"),
        r#"
local log_path = os.getenv("MARE_REPRO_BG_LOG")
mare.on("ui/resume", function()
    local f = io.open(log_path, "a")
    if f then f:write("resumed\n"); f:close() end
end)
"#,
    )
    .unwrap();

    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::addr_of_mut!(size),
            )
        },
        0
    );
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
    }

    let mut cmd = crate::common::mare_cmd();
    for (k, _) in std::env::vars_os() {
        if (k.to_string_lossy().starts_with("MARE_") && k != "MARE_TEST_OFFLINE")
            || matches!(k.to_str(), Some("GIT_DIR" | "GIT_WORK_TREE" | "GIT_INDEX_FILE"))
        {
            cmd.env_remove(k);
        }
    }
    cmd.args([
        "--model",
        "faux/echo",
        "--no-session",
        "--no-trust",
        "--set",
        "plugins.onboarding.plugins=false",
        "--set",
        "flavor=dark",
    ])
    .current_dir(&work)
    .env("MARE_HOME", &home)
    .env("MARE_REPRO_BG_LOG", &bg_log)
    .env("MARE_TERMINAL_CAPS", r#"[{"caps":{"screen_reader":false,"prefers_reduced_motion":false}}]"#)
    .env("TERM", "xterm-256color")
    .process_group(0)
    .stdin(Stdio::from(slave.try_clone().unwrap()))
    .stdout(Stdio::from(slave.try_clone().unwrap()))
    .stderr(Stdio::from(slave.try_clone().unwrap()));
    unsafe {
        cmd.pre_exec(|| {
            if libc::signal(libc::SIGTSTP, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let child = ChildGuard(cmd.spawn().unwrap());
    drop(cmd);
    let mare_pid = child.0.id() as libc::pid_t;

    let read_some = |master: &mut File, out: &mut Vec<u8>| {
        let mut pfd = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut pfd, 1, 25) } > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let mut buf = [0u8; 8192];
            if let Ok(n) = master.read(&mut buf) {
                out.extend_from_slice(&buf[..n]);
            }
        }
    };

    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !String::from_utf8_lossy(&out).contains("\x1b[c") {
        assert!(Instant::now() < deadline, "timed out waiting for startup DA1 query");
        read_some(&mut master, &mut out);
    }
    master.write_all(b"\x1b[?62;22c").unwrap();
    master.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !String::from_utf8_lossy(&out).contains(INPUT_BOX) {
        assert!(Instant::now() < deadline, "timed out waiting for input box");
        read_some(&mut master, &mut out);
    }

    let before_suspend = out.len();
    master.write_all(b"\x1a").unwrap();
    master.flush().unwrap();
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    let mut stopped = false;
    while Instant::now() < stop_deadline {
        let mut status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(mare_pid, &mut status, libc::WUNTRACED | libc::WNOHANG) };
        if rc == mare_pid && libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGTSTP {
            stopped = true;
            break;
        }
        read_some(&mut master, &mut out);
    }
    assert!(stopped, "mare did not stop on Ctrl+Z");

    assert_eq!(unsafe { libc::kill(-mare_pid, libc::SIGCONT) }, 0);
    let resume_deadline = Instant::now() + Duration::from_secs(15);
    while !std::fs::read_to_string(&bg_log).unwrap_or_default().contains("resumed") {
        assert!(Instant::now() < resume_deadline, "timed out waiting for ui/resume");
        read_some(&mut master, &mut out);
    }
    let drain_deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < drain_deadline {
        read_some(&mut master, &mut out);
    }
    assert!(
        !String::from_utf8_lossy(&out[before_suspend..]).contains("\x1b]11;?"),
        "explicit flavor=dark must not emit OSC 11 on resume"
    );
}

/// Issue #244: on Windows the console's Kitty CSI-u bytes must keep the terminal-provided base
/// layout key, so Ctrl+<Cyrillic с> clears the draft exactly like Ctrl+C. The production path is
/// the real binary under ConPTY: the test types into the editor, sends each key sequence, and
/// checks the rendered screen.
#[cfg(windows)]
#[test]
fn issue244_windows_csi_u_base_layout_key_clears_the_draft() {
    // Match the issue #244 reproduction: run the terminal probe, so the console is in the same
    // Kitty-keyboard mode as a real Windows Terminal. `start_pty` sets MARE_NO_TERM_PROBE, which
    // leaves ConPTY translating the injected Cyrillic CSI-u back into legacy ^C and hides the bug.
    let mut p = MareCmd::new().faux(json!([])).setup(r#"mare.plugin("onboarding", { plugins = false })"#).pty(100, 30);
    p.wait_screen("the input box", |s| s.contains(INPUT_BOX));

    let cases: [(&str, &[u8], &str); 3] = [
        ("ISSUE244_ALPHA", &b"\x1b[99;5u"[..], "plain CSI-u Ctrl+C"),
        ("ISSUE244_BRAVO", &b"\x1b[1089::99;5u"[..], "Cyrillic Ctrl+с with base layout c"),
        ("ISSUE244_CHARLIE", &b"\x03"[..], "legacy Ctrl+C"),
    ];
    for (draft, sequence, what) in cases {
        p.send(draft.as_bytes());
        p.wait_screen(&format!("{what} draft visible"), |s| s.contains(draft));
        p.send(sequence);
        // The live area repaints after the key; wait for it to settle before reading the screen so
        // a transient blank frame cannot look like a cleared draft.
        std::thread::sleep(Duration::from_millis(1500)); // sleep-ok: settle the live-area repaint after one key
        let screen = p.screen();
        assert!(!screen.contains(draft), "{what} must clear the draft; screen:\n{screen}");
    }

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for the PTY child to exit");
}

#[cfg(unix)]
fn has_separate_rows(screen: &str, first: &str, second: &str) -> bool {
    let mut first_row = None;
    for (idx, row) in screen.lines().enumerate() {
        if row.contains(first) && !row.contains(second) {
            first_row = Some(idx);
        } else if let Some(r1) = first_row
            && idx > r1
            && row.contains(second)
            && !row.contains(first)
        {
            return true;
        }
    }
    false
}

#[cfg(unix)]
#[test]
fn issue281_tmux_modify_other_keys_fallback_pty() {
    let mut p = MareCmd::new()
        .faux(json!([{ "text": "TMUX_ENTER_SUBMITTED" }]))
        .env("TMUX", "/tmp/tmux-1000/default,1,0")
        .pty(100, 30);
    p.wait_text("startup probe query", |s| s.contains("\x1b[c"));
    // Reply with CPR + DA1 without Kitty keyboard support (`CSI ? u` absent).
    p.send(b"\x1b[1;1R\x1b[?62;4c");
    p.wait_text("modifyOtherKeys enabled after non-Kitty probe in tmux", |s| {
        s.contains("\x1b[>4;2m") && s.contains("Ask mare anything")
    });

    // Wait for startup completion before sending prompt keys.
    p.prompt("/lua print('MOK_' .. 'READY')", "startup settled", |s| s.contains("MOK_READY"));

    p.send(b"line1");
    p.wait_screen("first line visible", |s| s.contains("line1"));
    // xterm modifyOtherKeys Shift+Enter must insert a newline without submitting.
    p.send(b"\x1b[27;2;13~line2");
    p.wait_screen("second line after modifyOtherKeys Shift+Enter", |s| s.contains("line1") && s.contains("line2"));
    let rendered = p.screen();
    assert!(
        has_separate_rows(&rendered, "line1", "line2") && !rendered.contains("line1line2"),
        "Shift+Enter must place line1 and line2 on separate rows:\n{rendered}"
    );
    assert!(
        !screen(&p.text()).contains("TMUX_ENTER_SUBMITTED"),
        "Shift+Enter must insert newline, not submit:\n{rendered}"
    );

    // Ctrl+C clears the multiline draft.
    p.send(b"\x03");
    p.wait_screen("Ctrl+C clears draft", |s| !s.contains("line1") && !s.contains("line2"));

    // Plain Enter submits normally.
    p.send(b"final\r");
    p.wait_screen("plain Enter submits prompt and turn settles", |s| {
        s.contains("TMUX_ENTER_SUBMITTED") && s.contains("Ask mare anything")
    });

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for the PTY child to exit");
    assert!(p.text().contains("\x1b[>4;0m"), "exit must disable modifyOtherKeys when enabled:\n{:?}", p.text());
}

#[cfg(unix)]
#[test]
fn issue281_real_tmux_extended_keys_shift_enter_pty() {
    let has_tmux = std::process::Command::new("tmux").arg("-V").output().map(|o| o.status.success()).unwrap_or(false);
    if !has_tmux {
        return;
    }

    let mut cmd = MareCmd::new().faux(json!([{ "text": "REAL_TMUX_SUBMITTED" }])).env_remove("TMUX");
    let home = cmd.home_path().to_path_buf();
    let conf = home.join("tmux-281.conf");
    let sock = home.join("tmux-281.sock");
    std::fs::write(&conf, "set -g extended-keys on\nset -s escape-time 10\nset -g status off\n").unwrap();
    let mare = mare_pty_program(&mut Vec::new()).to_string();
    cmd = cmd.shell_wrap(
        "sh",
        vec![
            "-c".to_string(),
            "tmux -f \"$1\" -S \"$2\" -u new-session -x 100 -y 30 \"$0\" --set plugins.onboarding.plugins=false; status=$?; tmux -S \"$2\" kill-server >/dev/null 2>&1 || true; exit $status".to_string(),
            mare,
            conf.to_string_lossy().into_owned(),
            sock.to_string_lossy().into_owned(),
        ],
    );
    let mut p = cmd.pty(100, 30);
    p.wait_screen("mare UI inside real tmux", |s| s.contains("Ask mare anything"));
    p.prompt("/lua print('REAL_TMUX_' .. 'READY')", "startup settled in tmux", |s| s.contains("REAL_TMUX_READY"));

    p.send(b"tmux1");
    p.wait_screen("first tmux line visible", |s| s.contains("tmux1"));
    // Send CSI-u Shift+Enter to the tmux client PTY; tmux only forwards it once the pane
    // negotiates modifyOtherKeys (\x1b[>4;2m).
    p.send(b"\x1b[13;2utmx2");
    p.wait_screen("Shift+Enter newline forwarded by tmux", |s| s.contains("tmux1") && s.contains("tmx2"));
    let rendered = p.screen();
    assert!(
        has_separate_rows(&rendered, "tmux1", "tmx2") && !rendered.contains("tmux1tmx2"),
        "Shift+Enter in real tmux must place tmux1 and tmx2 on separate rows:\n{rendered}"
    );
    assert!(
        !rendered.contains("REAL_TMUX_SUBMITTED"),
        "Shift+Enter in real tmux must insert newline, not submit:\n{rendered}"
    );

    // Ctrl+C clears draft without killing mare, then plain Enter submits.
    p.send(b"\x03");
    p.wait_screen("Ctrl+C in tmux clears draft", |s| !s.contains("tmux1") && !s.contains("tmx2"));
    p.send(b"go\r");
    p.wait_screen("plain Enter in tmux submits and turn settles", |s| {
        s.contains("REAL_TMUX_SUBMITTED") && s.contains("Ask mare anything")
    });

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for tmux session to exit");
}

#[cfg(unix)]
#[test]
fn issue282_283_pty_option_unicode_and_command_editing() {
    let mut p = MareCmd::new().faux(json!([])).pty(100, 30);
    p.wait_text("terminal capability probe query", |s| s.contains("\x1b[c"));
    p.send(b"\x1b[?1u\x1b[1;1R\x1b[?62;4c");
    p.wait_text("main UI with Kitty keyboard enabled", |s| s.contains("Ask mare anything") && s.contains("\x1b[>5u"));
    p.prompt("/lua print('KEY_PTY_' .. 'READY')", "startup settled", |s| s.contains("KEY_PTY_READY"));

    // #282: Option-composed Unicode (Alt+é via Kitty CSI-u 233;3u) inserts 'é'; Alt+x does not.
    p.send(b"ab\x1b[233;3u\x1b[120;3u");
    p.wait_screen("Option-composed é inserted without Alt+x", |s| s.contains("ab\u{00e9}"));
    assert!(!p.screen().contains("ab\u{00e9}x"), "Alt+x must not insert 'x':\n{}", p.screen());

    // #283: Command editing chords (<D-Left>, <D-k> unbound, <D-Right>, <D-BS>, <D-z>, <D-S-z>).
    p.send(b"\x1b[1;9Dsay ");
    p.wait_screen("Super+Left moved to line start", |s| s.contains("say ab\u{00e9}"));
    p.send(b"\x1b[107;9u");
    p.send(b"\x1b[1;9C!");
    p.wait_screen("Super+Right moved to line end without Super+k text", |s| s.contains("say ab\u{00e9}!"));
    assert!(!p.screen().contains("say kab\u{00e9}"), "unbound Super+k must not insert 'k':\n{}", p.screen());

    p.send(b"\x1b[127;9u");
    p.wait_screen("Super+Backspace kills to line start", |s| !s.contains("say ab\u{00e9}!"));
    p.send(b"\x1b[122;9u");
    p.wait_screen("Super+z undoes kill_line_start", |s| s.contains("say ab\u{00e9}!"));
    p.send(b"\x1b[122;10u");
    p.wait_screen("Super+Shift+z redoes kill_line_start", |s| !s.contains("say ab\u{00e9}!"));

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for PTY child to exit");
}

#[cfg(unix)]
#[test]
fn issue285_pty_unbracketed_paste_burst_tabs_and_newlines() {
    let mut p = start_pty(
        json!([{ "text": "PTY_WARMUP_DONE" }, { "text": "PTY_BURST_TAB_SUBMITTED" }]),
        false,
        "paste_burst = true",
        "",
        &[],
    );
    p.wait_text("the input box", |s| s.contains(INPUT_BOX));
    // Wait past paste_burst window after typing warmup prompt so Enter submits and settles startup.
    p.send(b"warmup");
    std::thread::sleep(Duration::from_millis(250)); // sleep-ok: keep warmup Enter outside unbracketed PasteBurst
    p.prompt("", "startup settled", |s| s.contains("PTY_WARMUP_DONE"));
    p.wait_screen("editor ready after warmup turn", |s| s.contains("Ask mare anything"));

    // Send a single unbracketed burst containing a Tab and an Enter.
    p.send(b"abcd\tx\ry");
    p.wait_screen("burst tab-expanded line and second line appear without submit", |s| {
        s.contains("abcd    x") && s.contains("y")
    });
    assert!(
        !p.screen().contains("PTY_BURST_TAB_SUBMITTED"),
        "Enter after Tab inside unbracketed burst must not submit:\n{}",
        p.screen()
    );

    // Expire the 200ms burst window, then Enter submits the whole multiline draft.
    std::thread::sleep(Duration::from_millis(250)); // sleep-ok: expire the 200ms unbracketed paste burst window
    p.send(b"\r");
    p.wait_screen("post-burst Enter submits draft and turn settles", |s| {
        s.contains("PTY_BURST_TAB_SUBMITTED") && s.contains("Ask mare anything")
    });
    let rendered = p.screen();
    assert!(rendered.contains("abcd    x"), "submitted draft must retain tab indentation:\n{rendered}");

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for PTY child to exit");
}

/// Shared helper for #440 PTY tests under Zellij (`flavor = "auto"`), logging `ui/background`
/// and `ui/resume` events via `init.lua` while reusing `MareCmd` / `PtySession`.
#[cfg(unix)]
fn start_zellij_bg_pty(bg_log: &Path, respond: impl FnMut(&[u8]) -> Option<Vec<u8>> + Send + 'static) -> PtySession {
    MareCmd::new()
        .args(["--set", "flavor=auto"])
        .init_tail(
            r#"
local log_path = os.getenv("MARE_REPRO_440_LOG")
local function append(line)
    local f = io.open(log_path, "a")
    if f then
        f:write(line .. "\n")
        f:close()
    end
end
mare.on("ui/background", function(ev)
    append(string.format("bg:%s:%d,%d,%d", tostring(ev.dark), ev.r, ev.g, ev.b))
end)
mare.on("ui/resume", function()
    append("resumed")
end)
"#,
        )
        .env("ZELLIJ", "1")
        .env("MARE_REPRO_440_LOG", bg_log)
        .respond(respond)
        .pty(80, 24)
}

#[cfg(unix)]
fn wait_bg_log(p: &PtySession, log: &Path, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(WAIT_SECS);
    loop {
        let contents = std::fs::read_to_string(log).unwrap_or_default();
        if contents.contains(needle) {
            return contents;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {needle:?} in bg log; log={contents:?}\nscreen:\n{}",
            p.screen()
        );
        // sleep-ok: poll interval waiting for async bg log file write from PTY child
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Issue #440: under a color-scheme-owning multiplexer (`ZELLIJ`), startup must actively query
/// `CSI ?996n`, bursts of live DEC 2031 (`CSI ?997;Pn n`) reports must coalesce follow-up OSC 11
/// queries over 100ms (without emitting extra `?996n` loops), and a later conflicting OSC 11 reply
/// must not override the DEC 2031 theme polarity.
#[cfg(unix)]
#[test]
fn live_dec2031_theme_change_coalesces_and_survives_later_osc11_repro_440() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let dir = tempfile::tempdir().unwrap();
    let bg_log = dir.path().join("bg.log");
    let replied_startup = Arc::new(AtomicBool::new(false));
    let replied_flag = replied_startup.clone();

    let mut p = start_zellij_bg_pty(&bg_log, move |snapshot| {
        if replied_flag.load(Ordering::Acquire) {
            return None;
        }
        let s = String::from_utf8_lossy(snapshot);
        if s.contains("\x1b]11;?")
            && s.contains("\x1b[?996n")
            && s.contains("\x1b[c")
            && replied_flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
        {
            return Some(b"\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[?997;1n\x1b[?62;22c".to_vec());
        }
        None
    });

    p.wait_text("startup UI and OSC11+?996n probe", |s| {
        s.contains("\x1b]11;?") && s.contains("\x1b[?996n") && s.contains(INPUT_BOX)
    });
    wait_bg_log(&p, &bg_log, "bg:true:0,0,0");

    // Burst 3 DEC 2031 Light reports; must coalesce into a single follow-up OSC 11 query (~100ms).
    let after_startup = p.bytes().len();
    p.send(b"\x1b[?997;2n\x1b[?997;2n\x1b[?997;2n");

    p.wait_raw("coalesced follow-up OSC 11 query", |bytes| {
        String::from_utf8_lossy(&bytes[after_startup..]).contains("\x1b]11;?")
    });
    // Allow 250ms settle window to confirm the 3 reports produced only 1 follow-up OSC 11 query
    // and zero re-emitted `CSI ?996n` queries.
    // sleep-ok: settle window verifying no extra coalesced OSC 11 / ?996n queries arrive
    std::thread::sleep(Duration::from_millis(250));
    let post_burst = p.bytes();
    let tail_str = String::from_utf8_lossy(&post_burst[after_startup..]);
    let follow_up_queries = tail_str.matches("\x1b]11;?").count();
    assert_eq!(
        follow_up_queries, 1,
        "burst of 3 DEC 2031 notifications must coalesce into 1 OSC 11 query, got {follow_up_queries}"
    );
    assert!(!tail_str.contains("\x1b[?996n"), "DEC 2031 debounce must only send OSC 11, not ?996n: {tail_str:?}");

    // Send a later conflicting dark OSC 11 reply (e.g. multiplexer outer bg): DEC 2031 Light must hold.
    p.send(b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\");
    let log_contents = wait_bg_log(&p, &bg_log, "30,30,30");
    let last_line = log_contents.lines().last().unwrap_or("");
    assert!(
        last_line.starts_with("bg:false:"),
        "later OSC 11 reply must not override DEC 2031 Light report; log={log_contents:?}"
    );
}

/// Issue #440: startup DEC 2031 without an OSC 11 RGB reply must still emit `ui/background` and
/// schedule a follow-up OSC 11 query, and `Ctrl+Z` -> `fg` resume in Zellij must clear stale
/// DEC 2031 state and re-query both OSC 11 and `CSI ?996n`.
#[cfg(unix)]
#[test]
fn zellij_startup_dec2031_without_rgb_and_sigtstp_resume_refresh_repro_440() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let dir = tempfile::tempdir().unwrap();
    let bg_log = dir.path().join("bg-startup-resume.log");
    let state_file = dir.path().join("job-stopped");
    let resume_file = dir.path().join("job-fg");
    let replied_startup = Arc::new(AtomicBool::new(false));
    let replied_flag = replied_startup.clone();

    let mare = mare_pty_program(&mut Vec::new()).to_string();
    // Tiny job-control wrapper inside `MareCmd::pty` so `mare` sits in a non-orphaned foreground
    // process group and genuinely stops on Ctrl+Z (`SIGTSTP`) then resumes on `fg` (`tcsetpgrp` + `SIGCONT`).
    let job_ctl_py = r#"
import os, signal, subprocess, sys, time
signal.signal(signal.SIGTTOU, signal.SIG_IGN)
signal.signal(signal.SIGTTIN, signal.SIG_IGN)
mare_bin, state_path, resume_path = sys.argv[1], sys.argv[2], sys.argv[3]
proc = subprocess.Popen(
    [mare_bin, "--model", "faux/echo", "--no-session", "--no-trust",
     "--set", "plugins.onboarding.plugins=false", "--set", "flavor=auto"],
    preexec_fn=lambda: os.setpgid(0, 0),
)
os.tcsetpgrp(0, proc.pid)
while True:
    pid, status = os.waitpid(proc.pid, os.WUNTRACED)
    if os.WIFSTOPPED(status):
        os.tcsetpgrp(0, os.getpgrp())
        with open(state_path, "w") as f:
            f.write("stopped\n")
        while not os.path.exists(resume_path):
            time.sleep(0.02)
        os.tcsetpgrp(0, proc.pid)
        os.killpg(proc.pid, signal.SIGCONT)
    else:
        sys.exit(os.waitstatus_to_exitcode(status))
"#;

    // Startup answers `?996n` + DA1 with DEC 2031 Light ONLY (no OSC 11 RGB reply).
    let mut p = MareCmd::new()
        .shell_wrap(
            "python3",
            vec![
                "-c".into(),
                job_ctl_py.into(),
                mare,
                state_file.to_string_lossy().into_owned(),
                resume_file.to_string_lossy().into_owned(),
            ],
        )
        .init_tail(
            r#"
local log_path = os.getenv("MARE_REPRO_440_LOG")
local function append(line)
    local f = io.open(log_path, "a")
    if f then
        f:write(line .. "\n")
        f:close()
    end
end
mare.on("ui/background", function(ev)
    append(string.format("bg:%s:%d,%d,%d", tostring(ev.dark), ev.r, ev.g, ev.b))
end)
mare.on("ui/resume", function()
    append("resumed")
end)
"#,
        )
        .env("ZELLIJ", "1")
        .env("MARE_REPRO_440_LOG", &bg_log)
        .respond(move |snapshot| {
            if replied_flag.load(Ordering::Acquire) {
                return None;
            }
            let s = String::from_utf8_lossy(snapshot);
            if s.contains("\x1b[?996n")
                && s.contains("\x1b[c")
                && replied_flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
            {
                return Some(b"\x1b[?997;2n\x1b[?62;22c".to_vec());
            }
            None
        })
        .pty(80, 24);

    // Startup must emit Light immediately and schedule a follow-up OSC 11 query even without RGB.
    wait_bg_log(&p, &bg_log, "bg:false:255,255,255");
    p.wait_text("startup UI", |s| s.contains(INPUT_BOX));
    let startup_osc11_count = p.text().matches("\x1b]11;?").count();
    if startup_osc11_count < 2 {
        p.wait_raw("startup follow-up OSC 11 query after DEC 2031 without RGB", |bytes| {
            String::from_utf8_lossy(bytes).matches("\x1b]11;?").count() >= 2
        });
    }

    // Answer the follow-up OSC 11 with dark RGB [30,30,30]; DEC 2031 Light must still win.
    p.send(b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\");
    let log_before_suspend = wait_bg_log(&p, &bg_log, "bg:false:30,30,30");
    assert!(
        log_before_suspend.contains("bg:false:30,30,30"),
        "startup DEC 2031 Light must hold against follow-up dark OSC 11; log={log_before_suspend:?}"
    );

    // Suspend via Ctrl+Z (`\x1a`), wait for the job-control parent to observe SIGTSTP, then `fg`.
    let before_suspend = p.bytes().len();
    p.send(b"\x1a");
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    while !state_file.exists() {
        assert!(Instant::now() < stop_deadline, "mare did not stop on Ctrl+Z; screen:\n{}", p.screen());
        // sleep-ok: poll interval waiting for job-control wrapper to report SIGTSTP stop
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::write(&resume_file, b"fg\n").unwrap();
    wait_bg_log(&p, &bg_log, "resumed");

    // Resume in Zellij must actively query BOTH OSC 11 and CSI ?996n.
    p.wait_raw("post-resume OSC 11 and ?996n queries", |bytes| {
        let post = String::from_utf8_lossy(&bytes[before_suspend..]);
        post.contains("\x1b]11;?") && post.contains("\x1b[?996n")
    });

    // Reply ONLY with dark OSC 11 first: stale pre-suspend Light (`Some(false)`) MUST have been
    // cleared on resume so dark OSC 11 produces `bg:true:0,0,0` (not poisoned by old Light state).
    p.send(b"\x1b]11;rgb:0000/0000/0000\x1b\\");
    wait_bg_log(&p, &bg_log, "bg:true:0,0,0");

    // Then answer `?996n` with DEC 2031 Dark (`?997;1n`) + conflicting light OSC 11 -> Dark holds.
    p.send(b"\x1b[?997;1n");
    p.send(b"\x1b]11;rgb:f0f0/f0f0/f0f0\x1b\\");
    let final_log = wait_bg_log(&p, &bg_log, "240,240,240");
    let last_line = final_log.lines().last().unwrap_or("");
    assert!(
        last_line.starts_with("bg:true:"),
        "fresh post-resume DEC 2031 Dark must govern conflicting OSC 11; log={final_log:?}"
    );
}

#[cfg(unix)]
#[test]
fn issue216_tmux_clipboard_fallback_reports_unavailable_passthrough_pty() {
    use std::os::unix::fs::PermissionsExt;

    struct TmuxGuard(Option<String>);
    impl Drop for TmuxGuard {
        fn drop(&mut self) {
            if let Some(sock) = &self.0 {
                let _ = std::process::Command::new("tmux").args(["-L", sock, "kill-server"]).status();
            }
        }
    }

    let mut _guard = TmuxGuard(None);
    let mut _shim_dir = None;
    let mut path_override: Option<String> = None;
    let mut tmux_env = String::new();
    let mut pane_id = String::new();

    let has_tmux = std::process::Command::new("tmux").arg("-V").output().map(|o| o.status.success()).unwrap_or(false);
    let mut used_real_tmux = false;
    if has_tmux {
        let sock = format!("mare-pty-216-{}", std::process::id());
        let started = std::process::Command::new("tmux")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XDG_SESSION_TYPE")
            .env("SSH_TTY", "/dev/pts/0")
            .env("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22")
            .args(["-L", &sock, "-f", "/dev/null", "new-session", "-d", "-s", "s", "sleep 120"])
            .status()
            .unwrap();
        if started.success() {
            _guard = TmuxGuard(Some(sock.clone()));
            let supports_passthrough = std::process::Command::new("tmux")
                .args(["-L", &sock, "set-option", "-g", "allow-passthrough", "off"])
                .status()
                .is_ok_and(|s| s.success());
            if supports_passthrough {
                let off = std::process::Command::new("tmux")
                    .args(["-L", &sock, "set-option", "-g", "set-clipboard", "off"])
                    .status()
                    .unwrap();
                assert!(off.success());
                let set_ssh = std::process::Command::new("tmux")
                    .args(["-L", &sock, "set-environment", "-t", "s", "SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22"])
                    .status()
                    .unwrap();
                assert!(set_ssh.success());
                let info_out = std::process::Command::new("tmux")
                    .args(["-L", &sock, "display-message", "-p", "-t", "s", "#{socket_path},#{pid},0 #{pane_id}"])
                    .output()
                    .unwrap();
                assert!(info_out.status.success());
                let info = String::from_utf8(info_out.stdout).unwrap();
                let (env_val, pane_val) = info.trim().split_once(' ').expect("socket and pane id");
                tmux_env = env_val.to_string();
                pane_id = pane_val.to_string();
                used_real_tmux = true;
            }
        }
    }
    if !used_real_tmux {
        // Host tmux is missing or pre-3.3 (no `allow-passthrough` option); exercise the real
        // binary against an isolated tmux shim reporting `set-clipboard off` and `allow-passthrough off`.
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("tmux");
        std::fs::write(
            &shim,
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"#{session_id}\"*) printf '$0\\n'; exit 0 ;;\n\
               *\"show-environment\"*) exit 0 ;;\n\
               *\"set-clipboard\"*) printf 'off\\n'; exit 0 ;;\n\
               *\"allow-passthrough\"*) printf 'off\\n'; exit 0 ;;\n\
               *) exit 1 ;;\n\
             esac\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&shim).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&shim, perms).unwrap();
        path_override = Some(format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap_or_default()));
        _shim_dir = Some(dir);
        tmux_env = "/tmp/mare-pty-216-shim,1,0".to_string();
        pane_id = "%0".to_string();
    }

    let mut cmd = MareCmd::new()
        .faux(json!([{ "text": "PTY_216_REPLY" }]))
        .no_term_probe()
        .env("TMUX", &tmux_env)
        .env("TMUX_PANE", &pane_id)
        .env("SSH_TTY", "/dev/pts/0")
        .env("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("MARE_TEST_CLIPBOARD");
    if let Some(ref p) = path_override {
        cmd = cmd.env("PATH", p);
    }
    let mut p = cmd.pty(100, 30);
    p.wait_screen("main UI", |s| s.contains("Ask mare anything"));
    p.prompt("hello", "assistant reply", |s| s.contains("PTY_216_REPLY"));
    p.wait_screen("turn settled", |s| s.contains("PTY_216_REPLY") && s.contains("Ask mare anything"));
    p.send(b"/copy\r");
    p.wait_screen("clipboard error notice", |s| s.contains("Could not copy"));

    let screen = p.screen();
    assert!(!screen.contains("Sent the response"), "must not claim OSC 52 succeeded:\n{screen}");
    let raw = p.text();
    assert!(!raw.contains("\x1bPtmux;"), "must not emit discarded tmux passthrough:\n{raw:?}");
    assert!(!raw.contains("\x1b]52;"), "must not emit OSC 52 when tmux passthrough is unavailable:\n{raw:?}");

    // Also verify the full error string returned by mare.clipboard.copy via /lua.
    p.prompt(
        r#"/lua local r = mare.clipboard.copy("clip"); print("CLIP_ERR=" .. tostring(r.ok) .. ":" .. tostring(r.error))"#,
        "clipboard error printed",
        |s| s.contains("CLIP_ERR=false:") && s.contains("allow-passthrough"),
    );

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for PTY child to exit");
}

#[cfg(unix)]
#[test]
fn issue296_gnu_screen_osc52_passthrough_pty() {
    let mut p = MareCmd::new()
        .faux(json!([{ "text": "PTY_296_REPLY" }]))
        .no_term_probe()
        .env("STY", "12345.pts-0.host")
        .env("TERM", "xterm-256color")
        .env("MARE_TEST_CLIPBOARD", "osc52")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .pty(100, 30);
    p.wait_screen("main UI", |s| s.contains("Ask mare anything"));
    p.prompt("hello", "assistant reply", |s| s.contains("PTY_296_REPLY"));
    p.wait_screen("turn settled", |s| s.contains("PTY_296_REPLY") && s.contains("Ask mare anything"));
    p.send(b"/copy\r");
    p.wait_screen("unverified terminal clipboard notice", |s| {
        s.contains("Sent the response") && s.contains("terminal clipboard")
    });

    // "PTY_296_REPLY" base64 = UFRZXzI5Nl9SRVBMWQ==
    p.wait_text("GNU screen DCS-wrapped OSC 52", |t| t.contains("\x1bP\x1b]52;c;UFRZXzI5Nl9SRVBMWQ==\x07\x1b\\"));

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for PTY child to exit");
}

#[cfg(unix)]
#[test]
fn issue216_ssh_with_term_tmux_only_emits_raw_osc52_pty() {
    let mut p = MareCmd::new()
        .faux(json!([{ "text": "PTY_SSH_TMUX_TERM" }]))
        .no_term_probe()
        .env("TERM", "tmux-256color")
        .env("SSH_TTY", "/dev/pts/0")
        .env("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .env_remove("MARE_TEST_CLIPBOARD")
        .pty(100, 30);
    p.wait_screen("main UI", |s| s.contains("Ask mare anything"));
    p.prompt("hello", "assistant reply", |s| s.contains("PTY_SSH_TMUX_TERM"));
    p.wait_screen("turn settled", |s| s.contains("PTY_SSH_TMUX_TERM") && s.contains("Ask mare anything"));
    p.send(b"/copy\r");
    p.wait_screen("unverified terminal clipboard notice", |s| {
        s.contains("Sent the response") && s.contains("terminal clipboard")
    });

    // "PTY_SSH_TMUX_TERM" base64 = UFRZX1NTSF9UTVVYX1RFUk0=
    p.wait_text("raw OSC 52 without tmux DCS", |t| t.contains("\x1b]52;c;UFRZX1NTSF9UTVVYX1RFUk0=\x07"));
    assert!(!p.text().contains("\x1bPtmux;"), "must not wrap raw OSC 52 in tmux DCS when TMUX/TMUX_PANE are unset");

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for PTY child to exit");
}

#[cfg(unix)]
#[test]
fn issue296_ssh_with_term_screen_only_emits_raw_osc52_pty() {
    let mut p = MareCmd::new()
        .faux(json!([{ "text": "PTY_SSH_SCR_TERM" }]))
        .no_term_probe()
        .env("TERM", "screen-256color")
        .env("SSH_TTY", "/dev/pts/0")
        .env("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .env_remove("MARE_TEST_CLIPBOARD")
        .pty(100, 30);
    p.wait_screen("main UI", |s| s.contains("Ask mare anything"));
    p.prompt("hello", "assistant reply", |s| s.contains("PTY_SSH_SCR_TERM"));
    p.wait_screen("turn settled", |s| s.contains("PTY_SSH_SCR_TERM") && s.contains("Ask mare anything"));
    p.send(b"/copy\r");
    p.wait_screen("unverified terminal clipboard notice", |s| {
        s.contains("Sent the response") && s.contains("terminal clipboard")
    });

    // "PTY_SSH_SCR_TERM" base64 = UFRZX1NTSF9TQ1JfVEVSTQ==
    p.wait_text("raw OSC 52 without screen DCS", |t| t.contains("\x1b]52;c;UFRZX1NTSF9TQ1JfVEVSTQ==\x07"));
    assert!(!p.text().contains("\x1bP\x1b]52;"), "must not wrap raw OSC 52 in screen DCS when STY is unset");

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for PTY child to exit");
}

#[cfg(unix)]
#[test]
fn issue219_229_250_287_pty_tui_enhancements() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let replied = Arc::new(AtomicBool::new(false));
    let replied_flag = Arc::clone(&replied);
    let mut p = MareCmd::new()
        .faux(json!([]))
        .args(["--no-alt-screen"])
        .respond(move |snapshot| {
            if replied_flag.load(Ordering::Acquire) {
                return None;
            }
            let s = String::from_utf8_lossy(snapshot);
            if s.contains("\x1b[?u")
                && s.contains("\x1b[c")
                && replied_flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
            {
                return Some(b"\x1b[?5u\x1b[?62;22c".to_vec());
            }
            None
        })
        .pty(100, 24);

    p.wait_screen("startup", |s| s.contains(INPUT_BOX));
    p.wait_raw("kitty keyboard enabled", |bytes| String::from_utf8_lossy(bytes).contains("\x1b[>5u"));

    // #250 + #229: Built-in `/` completion PageDown/PageUp + Kitty Ctrl+[ dismisses
    p.send(b"/");
    p.wait_screen("completion at 1/", |s| s.contains("Commands") && s.contains("1/"));
    p.send(b"\x1b[6~");
    p.wait_screen("completion paged down to 11/", |s| s.contains("11/"));
    p.send(b"\x1b[5~");
    p.wait_screen("completion paged up to 1/", |s| s.contains(" 1/"));
    p.send(b"\x1b[91;5u");
    p.wait_screen("completion dismissed by Ctrl+[", |s| !s.contains("Commands"));
    p.send(b"\x15"); // Ctrl+U clear input
    p.wait_screen("input cleared", |s| s.contains("Ask mare anything"));

    // #250 + #287 + #229: Shortcut help Ctrl+N / Ctrl+P / PageDown / Kitty Ctrl+[
    p.send(b"?");
    p.wait_screen("help open", |s| s.contains("Keys") && s.contains(" 1 of "));
    p.send(b"\x0e");
    p.wait_screen("help Ctrl+N to 2 of", |s| s.contains(" 2 of "));
    p.send(b"\x10");
    p.wait_screen("help Ctrl+P to 1 of", |s| s.contains(" 1 of "));
    p.send(b"\x1b[6~");
    p.wait_screen("help PageDown moved off 1 of", |s| !s.contains(" 1 of "));
    p.send(b"\x1b[91;5u");
    p.wait_screen("help dismissed by Ctrl+[", |s| !s.contains("Keys") && s.contains(INPUT_BOX));

    // #287 + #229: Select picker Ctrl+N / Ctrl+P / Ctrl+O preview + Kitty Ctrl+[
    p.send(
        b"/lua mare.task.spawn(function() mare.ui.select({ title = 'PtySelect', items = { { label = 'AlphaRow', preview = mare.ui.Line('PV_ONE') }, { label = 'BetaRow', preview = mare.ui.Line('PV_TWO') }, { label = 'GammaRow', preview = mare.ui.Line('PV_THREE') } } }) end)\r",
    );
    p.wait_screen("select open with preview hint", |s| {
        s.contains("PtySelect") && s.contains("PV_ONE") && s.contains("Ctrl+O toggle preview")
    });
    p.send(b"\x0e");
    p.wait_screen("select Ctrl+N to 2 of 3", |s| s.contains("2 of 3") && s.contains("PV_TWO"));
    p.send(b"\x0f");
    p.wait_screen("select Ctrl+O hides preview", |s| !s.contains("PV_TWO"));
    p.send(b"\x10");
    p.wait_screen("select Ctrl+P to 1 of 3", |s| s.contains("1 of 3"));
    p.send(b"\x1b[91;5u");
    p.wait_screen("select dismissed by Ctrl+[", |s| !s.contains("1 of 3") && !s.contains("2 of 3"));

    // #219 + #229: Transcript overlay enables ?1000h?1006h, scrolls on SGR wheel, disables on close
    p.send(
        b"/lua for i=1,40 do local id=mare.ui.push('assistant',{markdown=string.format('TR_LINE_%02d',i)}) mare.ui.finish(id) end\r",
    );
    p.wait_screen("transcript populated", |s| s.contains("TR_LINE_40"));
    let before_tr = p.bytes().len();
    p.send(b"\x14");
    p.wait_raw("transcript wheel mouse enabled", |bytes| {
        let s = String::from_utf8_lossy(&bytes[before_tr..]);
        s.contains("\x1b[?1049h") && s.contains("\x1b[?1000h\x1b[?1006h")
    });
    p.wait_screen("transcript shows TR_LINE_40", |s| s.contains("TR_LINE_40"));
    for _ in 0..10 {
        p.send(b"\x1b[<64;10;5M");
    }
    p.wait_screen("transcript scrolled up off TR_LINE_40", |s| !s.contains("TR_LINE_40"));
    let before_close = p.bytes().len();
    p.send(b"\x1b[91;5u");
    p.wait_raw("transcript closed and wheel mouse disabled", |bytes| {
        let s = String::from_utf8_lossy(&bytes[before_close..]);
        s.contains("\x1b[?1006l\x1b[?1000l") && s.contains("\x1b[?1049l")
    });
    p.wait_screen("back on main screen", |s| s.contains(INPUT_BOX));
}

/// Real-binary PTY verification for #284: width resize replays history and redraws the live area
/// within the same synchronized update (`\x1b[?2026h ... \x1b[3J ... LIVE_PTY_DRAFT ... \x1b[?2026l`).
#[cfg(unix)]
#[test]
fn pty_resize_reflow_combines_history_and_live_area_in_single_sync_update() {
    let mut p = start_pty(
        json!([{ "text": "PTY_HISTORY_MARKER" }]),
        false,
        "terminal = { alternate_screen = \"never\" }",
        "",
        &[],
    );
    p.wait_text("startup UI", |s| s.contains(INPUT_BOX));
    p.prompt("hello", "committed history", |s| s.contains("PTY_HISTORY_MARKER"));
    p.send(b"LIVE_PTY_DRAFT");
    p.wait_text("live draft visible before resize", |s| s.contains("LIVE_PTY_DRAFT"));

    let before_screen = p.screen();
    assert!(before_screen.contains("PTY_HISTORY_MARKER") && before_screen.contains("LIVE_PTY_DRAFT"));
    let mark = p.bytes().len();

    p.resize(60, 24);
    p.wait_raw("resize rebuild + live redraw in same sync block", |bytes| {
        let post = String::from_utf8_lossy(&bytes[mark..]);
        let Some(replay_pos) = post.find("\x1b[3J") else { return false };
        let Some(sync_start) = post[..replay_pos].rfind("\x1b[?2026h") else { return false };
        let Some(sync_end) = post[replay_pos..].find("\x1b[?2026l").map(|r| replay_pos + r) else {
            return false;
        };
        let sync_block = &post[sync_start..sync_end];
        sync_block.contains("PTY_HISTORY_MARKER") && sync_block.contains("LIVE_PTY_DRAFT")
    });
    p.wait_text("resized screen keeps history and draft", |s| {
        s.contains("PTY_HISTORY_MARKER") && s.contains("LIVE_PTY_DRAFT")
    });
}

#[cfg(unix)]
#[test]
fn startup_probe_handoff_preserves_partial_dcs_reply() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let cmd = MareCmd::new();
    let probe_done = cmd.home_path().join("probe-done.json");
    let answered = Arc::new(AtomicBool::new(false));
    let mut p = cmd
        .faux(json!([]))
        .env("PROBE_DONE_FILE", &probe_done)
        .init_tail(
            "mare.on(\"ui/caps-changed\", function(c)\n\
               if type(c.da1) == \"table\" and #c.da1 > 0 then\n\
                 mare.fs.write(mare.env(\"PROBE_DONE_FILE\"), mare.json.encode({ probed = true }))\n\
               end\n\
             end)\n",
        )
        .respond(move |buf| {
            // DA1 arrives before an incomplete XTVERSION DCS reply in the startup probe read.
            if !answered.load(Ordering::Relaxed) && buf.windows(3).any(|w| w == b"\x1b[c") {
                answered.store(true, Ordering::Relaxed);
                Some(b"\x1b[?62;22c\x1bP>|Wez".to_vec())
            } else {
                None
            }
        })
        .pty(100, 24);
    // Wait deterministically for probe handoff (`ui/caps-changed` with `probed = true`) before
    // sending the rest of the split DCS so we never race against `CONTROL_REPLY_TIMEOUT`.
    let deadline = Instant::now() + Duration::from_secs(WAIT_SECS);
    loop {
        if let Ok(raw) = std::fs::read_to_string(&probe_done)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && val["probed"] == json!(true)
        {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for probe handoff marker");
        // sleep-ok: tight 5ms poll avoids eating into the 250ms CONTROL_REPLY_TIMEOUT budget
        std::thread::sleep(Duration::from_millis(5));
    }
    p.send(b"Term 2024\x1b\\hello");
    p.wait_text("user text reached prompt", |s| screen(s).contains("hello"));
    let scr = screen(&p.text());
    assert!(
        !scr.contains("Term 2024") && !scr.contains("Wez"),
        "partial DCS continuation leaked into prompt editor across probe handoff:\n{scr}"
    );
    p.send(b"\x03");
    p.wait_text("cleared", |s| !screen(s).contains("hello"));
    p.send(b"\x04");
    p.wait_exit(15);
}

/// Real-binary PTY verification for #255: `terminal.clipboard = "terminal"` routes `/copy`
/// directly through OSC 52 without calling native/WSL helpers (`MARE_TEST_CLIPBOARD=slow:10000`).
#[cfg(unix)]
#[test]
fn issue255_terminal_clipboard_option_routes_copy_to_osc52_pty() {
    let mut p = MareCmd::new()
        .faux(json!([{ "text": "PTY_TERM_CLIP_255" }]))
        .setup(r#"terminal = { clipboard = "terminal" }"#)
        .env("MARE_TEST_CLIPBOARD", "slow:10000")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .no_term_probe()
        .pty(100, 24);

    p.wait_screen("startup UI", |s| s.contains(INPUT_BOX));
    p.prompt("hello", "assistant reply", |s| s.contains("PTY_TERM_CLIP_255"));
    p.wait_screen("turn settled", |s| s.contains("PTY_TERM_CLIP_255") && s.contains("Ask mare anything"));
    let copy_started = Instant::now();
    p.send(b"/copy\r");
    p.wait_screen("terminal clipboard notice", |s| s.contains("Sent the response") && s.contains("terminal clipboard"));
    // "PTY_TERM_CLIP_255" base64 = UFRZX1RFUk1fQ0xJUF8yNTU=
    p.wait_text("OSC 52 sequence emitted", |t| t.contains("\x1b]52;c;UFRZX1RFUk1fQ0xJUF8yNTU=\x07"));
    assert!(
        copy_started.elapsed() < Duration::from_secs(5),
        "explicit terminal clipboard must skip slow:10000 WSL helper rather than waiting for fallback (elapsed={:?})",
        copy_started.elapsed()
    );

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for PTY child to exit");
}

/// Real-binary PTY verification for #444: `/usage` overlay renders omitted reasoning (no suffix),
/// explicit zero `(0 reasoning)`, positive `(30 reasoning)`, and fixed cost accounting without `fake_ui`.
#[test]
fn issue444_usage_overlay_displays_reasoning_and_cost_pty() {
    let plugin_src = r#"
return {
	name = "usage_reas_444",
	inject = { "llm" },
	apply = function(ctx)
		local turn = 0
		ctx.llm:register_provider({
			provider = "reas",
			no_key = true,
			is_configured = function() return true end,
			models = {
				{
					model_id = "m",
					name = "Reas",
					context_window = 100000,
					max_output = 4096,
					cost = { input = 1, output = 2, cache_read = 0, cache_write = 0 },
				},
			},
			stream = function(_, emit)
				turn = turn + 1
				local u = { input = 100, output = 50, cache_read = 0, cache_write = 0 }
				local tag = "PTY_REAS_OMIT_444"
				if turn == 2 then
					u.reasoning = 0
					tag = "PTY_REAS_ZERO_444"
				elseif turn >= 3 then
					u.reasoning = 30
					tag = "PTY_REAS_POS_444"
				end
				if emit then
					emit({ type = "text_delta", delta = tag })
				end
				return {
					role = "assistant",
					stop_reason = "stop",
					content = { { type = "text", text = tag } },
					usage = u,
				}
			end,
		})
		ctx:on("app/ready", function()
			assert(ctx.llm:set_model("reas/m"))
		end)
	end,
}
"#;
    let mut p = MareCmd::new().faux(json!([])).plugin("usage_reas_444", plugin_src).no_term_probe().pty(100, 28);

    p.wait_screen("startup UI", |s| s.contains(INPUT_BOX));

    // 1) Unreported reasoning stays omitted in `/usage` with fixed cost $0.0002.
    p.prompt_screen("turn1", "reas turn 1 usage", |t| t.contains("150/100k"));
    p.wait_screen("turn 1 settled", |s| s.contains("PTY_REAS_OMIT_444") && s.contains("Ask mare anything"));
    p.prompt_screen("/usage", "/usage omits unreported reasoning", |t| t.contains("$0.0002"));
    p.wait_screen("/usage omits unreported reasoning", |s| {
        s.contains("Usage") && s.contains("$0.0002") && s.contains("output")
    });
    let screen1 = p.screen();
    assert!(!screen1.contains("reasoning"), "omitted reasoning must not appear in /usage:\n{screen1}");
    p.send(b"\x1b");
    p.wait_screen("Usage overlay 1 closed", |s| !s.contains("$0.0002") && s.contains(INPUT_BOX));

    // 2) Explicit 0 reasoning appears as `100 (0 reasoning)` with fixed cost $0.0004.
    p.prompt_screen("turn2", "reas turn 2 usage", |t| t.contains("150/100k") && t.contains("PTY_REAS_ZERO_444"));
    p.wait_screen("turn 2 settled", |s| s.contains("PTY_REAS_ZERO_444") && s.contains("Ask mare anything"));
    p.prompt_screen("/usage", "/usage shows explicit zero reasoning", |t| t.contains("100 (0 reasoning)"));
    p.wait_screen("/usage shows explicit zero reasoning", |s| {
        s.contains("Usage") && s.contains("100 (0 reasoning)") && s.contains("$0.0004")
    });
    p.send(b"\x1b");
    p.wait_screen("Usage overlay 2 closed", |s| !s.contains("100 (0 reasoning)") && s.contains(INPUT_BOX));

    // 3) Positive reasoning accumulates to `150 (30 reasoning)` with fixed cost $0.0006.
    p.prompt_screen("turn3", "reas turn 3 usage", |t| t.contains("PTY_REAS_POS_444"));
    p.wait_screen("turn 3 settled", |s| s.contains("PTY_REAS_POS_444") && s.contains("Ask mare anything"));
    p.prompt_screen("/usage", "/usage shows positive reasoning and fixed cost", |t| t.contains("150 (30 reasoning)"));
    p.wait_screen("/usage shows positive reasoning and fixed cost", |s| {
        s.contains("Usage") && s.contains("150 (30 reasoning)") && s.contains("$0.0006")
    });
    p.send(b"\x1b");
    p.wait_screen("Usage overlay 3 closed", |s| !s.contains("150 (30 reasoning)") && s.contains(INPUT_BOX));

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for PTY child to exit");
}

/// Real-binary PTY verification for #446 (part 1): `/side` failure backfill queued while an
/// external editor (`Ctrl+G`) owns the terminal is preserved ahead of edited text upon return.
#[cfg(unix)]
#[test]
fn issue446_external_editor_side_backfill_pty() {
    struct ReleaseGuard(PathBuf);
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "release");
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let app_ready = dir.path().join("app_ready");
    let ready = dir.path().join("ready");
    let backfilled = dir.path().join("backfilled");
    let release = dir.path().join("release");
    let _release_guard = ReleaseGuard(release.clone());
    let script = dir.path().join("editor.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ntouch '{}'\ni=0\nwhile [ ! -f '{}' ] && [ \"$i\" -lt 500 ]; do sleep 0.02; i=$((i + 1)); done\nprintf 'from external editor\\n' > \"$1\"\n",
            ready.display(),
            release.display(),
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let plugin_src = format!(
        r#"
return {{
	name = "side_trigger_446",
	inject = {{ "commands", "task" }},
	apply = function(ctx)
		local app_ready = {app_ready_lit}
		local ready = {ready_lit}
		local backfilled = {backfilled_lit}
		ctx:on("app/ready", function()
			local ar = assert(io.open(app_ready, "w"))
			ar:write("ready")
			ar:close()
		end)
		ctx:every(20, function()
			local f = io.open(ready, "r")
			if not f then
				return true
			end
			f:close()
			ctx:spawn(function()
				local ok, err = pcall(function()
					ctx.commands:run("/side why failed")
				end)
				local b = assert(io.open(backfilled, "w"))
				b:write(ok and "done" or ("err:" .. tostring(err)))
				b:close()
			end)
			return false
		end)
	end,
}}
"#,
        app_ready_lit = serde_json::to_string(&app_ready.to_string_lossy().as_ref()).unwrap(),
        ready_lit = serde_json::to_string(&ready.to_string_lossy().as_ref()).unwrap(),
        backfilled_lit = serde_json::to_string(&backfilled.to_string_lossy().as_ref()).unwrap(),
    );

    let cmd = MareCmd::new().no_init().no_term_probe().env("EDITOR", &script).plugin("side_trigger_446", &plugin_src);
    let cfg_dir = cmd.home_path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("init.lua"),
        "mare.setup { logo = false, model = \"\", plugins = { onboarding = { enabled = false }, [\"provider-faux\"] = { enabled = false } } }\n",
    )
    .unwrap();
    let mut p = cmd.pty(100, 24);

    p.wait_screen("startup UI", |s| s.contains(INPUT_BOX));
    let ready_deadline = Instant::now() + Duration::from_secs(WAIT_SECS);
    while !app_ready.exists() {
        assert!(Instant::now() < ready_deadline, "timed out waiting for app/ready; screen:\n{}", p.screen());
        // sleep-ok: polls for app/ready marker before triggering Ctrl+G past startup gate
        std::thread::sleep(Duration::from_millis(20));
    }
    p.send(b"\x07"); // Ctrl+G launches external editor

    let deadline = Instant::now() + Duration::from_secs(WAIT_SECS);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for external editor ready marker; screen:\n{}",
            p.screen()
        );
        // sleep-ok: polls for marker written by external editor script
        std::thread::sleep(Duration::from_millis(20));
    }
    while !backfilled.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for /side failure backfill while editor open");
        // sleep-ok: polls for marker written by Lua plugin after /side runs
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::write(&release, "go").unwrap();

    p.wait_screen("restored input preserves backfill ahead of external editor text", |s| {
        s.contains("/side why failed") && s.contains("from external editor")
    });
    let screen = p.screen();
    let backfill_pos = screen.find("/side why failed").expect("/side backfill visible");
    let editor_pos = screen.find("from external editor").expect("editor text visible");
    assert!(backfill_pos < editor_pos, "backfill must precede edited text:\n{screen}");

    p.send(b"\x15"); // Ctrl+U clears the input box so Ctrl+D exits cleanly
    p.send(b"\x03");
    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for PTY child to exit");
}

/// Real-binary PTY verification for #446 (part 2): `/btw` on a brand-new empty session and
/// `/side` after `/compact` both render `SIDE · Esc / /side back` and their answers cleanly.
#[test]
fn issue446_empty_session_btw_and_compact_side_pty() {
    let long_a1 = format!("compacted turn one {}", "work ".repeat(800));
    let long_u2 = format!("second long turn {}", "keep ".repeat(200));
    let mut p = MareCmd::new()
        .faux(json!([
            { "text": "EMPTY_BTW_PTY_446" },
            { "text": long_a1 },
            { "text": "MAIN_TWO_PTY_446" },
            { "text": "## Summary\nCompacted summary text." },
            { "text": "SIDE_AFTER_COMPACT_PTY_446" }
        ]))
        .setup("plugins = { permissions = { enabled = false }, compact = { keep_recent_tokens = 100, recent_user_tokens = 0 } }")
        .no_term_probe()
        .pty(100, 30);

    p.wait_screen("startup UI", |s| s.contains(INPUT_BOX));

    // 1. Brand-new empty session `/btw` succeeds and exits back cleanly on Esc.
    p.prompt_screen("/btw hello from empty", "empty-session /btw rendered", |t| t.contains("EMPTY_BTW_PTY_446"));
    p.wait_screen("empty-session /btw header settled", |s| {
        s.contains("SIDE · Esc / /side back") && s.contains("EMPTY_BTW_PTY_446")
    });
    p.send(b"\x1b");
    p.wait_screen("side view closed after /btw", |s| !s.contains("SIDE · Esc"));

    // 2. Two main turns + `/compact`, then `/side` renders its answer once.
    p.prompt_screen("first long turn", "first main reply", |s| {
        s.contains("work work work") && (s.contains("5k/100k") || s.contains("6k/100k"))
    });
    p.wait_screen("first turn settled", |s| s.contains("Ask mare anything"));
    p.prompt_screen(&long_u2, "second main reply", |s| s.contains("MAIN_TWO_PTY_446"));
    p.wait_screen("second turn settled", |s| s.contains("MAIN_TWO_PTY_446") && s.contains("Ask mare anything"));

    p.prompt_screen("/compact", "compaction completed", |t| t.contains("Compacted"));
    p.wait_screen("compaction completed", |s| s.contains("Compacted") && s.contains(INPUT_BOX));

    p.prompt_screen("/side What happened?", "/side after compact rendered", |t| {
        t.contains("SIDE_AFTER_COMPACT_PTY_446")
    });
    p.wait_screen("/side after compact rendered", |s| {
        s.contains("SIDE · Esc / /side back") && s.contains("SIDE_AFTER_COMPACT_PTY_446")
    });
    let screen = p.screen();
    assert_eq!(
        screen.matches("SIDE_AFTER_COMPACT_PTY_446").count(),
        1,
        "/side after compact must render once:\n{screen}"
    );
    p.send(b"\x1b");
    p.wait_screen("side closed after /side", |s| !s.contains("SIDE · Esc") && s.contains(INPUT_BOX));

    p.send(b"\x04");
    assert!(p.wait_exit(15), "timed out waiting for PTY child to exit");
}

#[cfg(unix)]
fn spawn_xtversion_responder(
    reply: &'static [u8],
) -> (std::sync::Arc<std::sync::atomic::AtomicBool>, impl FnMut(&[u8]) -> Option<Vec<u8>> + Send + 'static) {
    let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cb_flag = std::sync::Arc::clone(&answered);
    let responder = move |buf: &[u8]| {
        if !cb_flag.load(std::sync::atomic::Ordering::Relaxed)
            && buf.windows(4).any(|w| w == b"\x1b[>q")
            && buf.windows(3).any(|w| w == b"\x1b[c")
        {
            cb_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            Some(reply.to_vec())
        } else {
            None
        }
    };
    (answered, responder)
}

/// Real-binary PTY verification for #620: inherited `KITTY_WINDOW_ID`/`ITERM_SESSION_ID`
/// do not override `TERM_PROGRAM=vscode`.
#[cfg(unix)]
#[test]
fn issue620_pty_term_program_vscode_overrides_inherited_markers() {
    let cmd = MareCmd::new()
        .arg("--no-session")
        .no_term_probe()
        .faux(json!([]))
        .env("TERM_PROGRAM", "vscode")
        .env("TERM", "xterm-256color")
        .env("KITTY_WINDOW_ID", "1")
        .env("ITERM_SESSION_ID", "w0t0p0")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .env_remove("ZELLIJ");
    let (cmd, caps_report) = cmd.report("ui/caps");
    let mut p = cmd.pty(100, 24);
    let caps = p.wait_file(&caps_report);
    assert_eq!(caps["images"], "none", "vscode must override inherited markers: {caps}");
    assert_eq!(caps["hyperlinks"], true, "vscode supports hyperlinks: {caps}");
    p.wait_screen("startup", |s| s.contains(INPUT_BOX));
    p.send(b"\x04");
    assert!(p.wait_exit(15));
}

/// Real-binary PTY verification for #620: live `XTVERSION="libvterm 0.3.3"` suppresses inherited
/// `KITTY_WINDOW_ID`, and `ui/caps` waterfall overrides still apply afterward.
#[cfg(unix)]
#[test]
fn issue620_pty_libvterm_probe_and_ui_caps_override() {
    let (answered, responder) = spawn_xtversion_responder(b"\x1bP>|libvterm 0.3.3\x1b\\\x1b[3;1R\x1b[?62;22c");
    let caps_dir = tempfile::tempdir().unwrap();
    let caps_dir_lit = serde_json::to_string(&caps_dir.path().to_string_lossy().into_owned()).unwrap();
    let init_tail = format!(
        "mare.on('ui/caps', function(c)\n\
           if c.xtversion == 'libvterm 0.3.3' and c.images == 'none' then\n\
             c._saw_auto_none = true\n\
             c.images = 'iterm2'\n\
           end\n\
           return c\n\
         end)\n\
         local caps_seq = 0\n\
         mare.on('ui/caps-changed', function(ev)\n\
           caps_seq = caps_seq + 1\n\
           mare.fs.write({caps_dir_lit} .. '/caps-' .. caps_seq .. '.json', mare.json.encode(ev or {{}}), {{ atomic = true }})\n\
         end)\n"
    );
    let cmd = MareCmd::new()
        .arg("--no-session")
        .faux(json!([]))
        .init_tail(&init_tail)
        .env("TERM", "xterm-256color")
        .env("KITTY_WINDOW_ID", "1")
        .env_remove("TERM_PROGRAM")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .env_remove("ZELLIJ")
        .respond(responder);
    let mut p = cmd.pty(100, 24);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(WAIT_SECS);
    let caps = loop {
        let mut seen = Vec::new();
        if let Ok(entries) = std::fs::read_dir(caps_dir.path()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("json")
                    && let Ok(raw) = std::fs::read_to_string(&path)
                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                {
                    if val.get("_saw_auto_none") == Some(&json!(true)) && val.get("images") == Some(&json!("iterm2")) {
                        seen.push((path, val));
                        break;
                    }
                    seen.push((path, val));
                }
            }
        }
        if let Some((_, matched)) = seen.iter().find(|(_, val)| {
            val.get("_saw_auto_none") == Some(&json!(true)) && val.get("images") == Some(&json!("iterm2"))
        }) {
            break matched.clone();
        }
        assert!(
            std::time::Instant::now() < end,
            "timed out waiting for ui/caps waterfall override in {}; seen={seen:?}\nscreen:\n{}",
            caps_dir.path().display(),
            p.screen()
        );
        std::thread::sleep(std::time::Duration::from_millis(20)); // sleep-ok: poll JSON report files
    };
    assert!(answered.load(std::sync::atomic::Ordering::Relaxed), "probe must have been answered");
    assert_eq!(caps["xtversion"], "libvterm 0.3.3", "parsed xtversion must be recorded: {caps}");
    assert_eq!(caps["_saw_auto_none"], true, "auto-detection must resolve none before ui/caps override: {caps}");
    assert_eq!(caps["images"], "iterm2", "ui/caps waterfall override must win over auto-detection: {caps}");
    assert_eq!(caps["hyperlinks"], false, "libvterm probe must suppress stale outer marker hyperlinks: {caps}");
    p.send(b"\x04");
    assert!(p.wait_exit(15));
}

/// Real-binary PTY verification for #620: explicit `images_protocol = 'kitty'` wins even when
/// startup probe answers `XTVERSION="libvterm 0.3.3"`.
#[cfg(unix)]
#[test]
fn issue620_pty_explicit_images_protocol_wins_over_probe() {
    let (answered, responder) = spawn_xtversion_responder(b"\x1bP>|libvterm 0.3.3\x1b\\\x1b[3;1R\x1b[?62;22c");
    let cmd = MareCmd::new()
        .arg("--no-session")
        .faux(json!([]))
        .setup("images_protocol = 'kitty'")
        .env("TERM", "xterm-256color")
        .env("KITTY_WINDOW_ID", "1")
        .env_remove("TERM_PROGRAM")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .env_remove("ZELLIJ")
        .respond(responder);
    let (cmd, caps_report) = cmd.report("ui/caps");
    let mut p = cmd.pty(100, 24);
    let caps = p.wait_file(&caps_report);
    assert!(answered.load(std::sync::atomic::Ordering::Relaxed), "probe must have been answered");
    assert_eq!(caps["xtversion"], "libvterm 0.3.3", "parsed xtversion must be recorded: {caps}");
    assert_eq!(caps["images"], "kitty", "explicit images_protocol override must win: {caps}");
    p.send(b"\x04");
    assert!(p.wait_exit(15));
}

#[cfg(unix)]
fn assert_positive_probe_overrides_stale_term_program(expected_xt: &str, reply: &'static [u8], expected_proto: &str) {
    let (answered, responder) = spawn_xtversion_responder(reply);
    let cmd = MareCmd::new()
        .arg("--no-session")
        .faux(json!([]))
        .env("TERM", "xterm-256color")
        .env("TERM_PROGRAM", "Apple_Terminal")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .env_remove("ZELLIJ")
        .respond(responder);
    let (cmd, caps_report) = cmd.report("ui/caps");
    let mut p = cmd.pty(100, 24);
    let caps = p.wait_file(&caps_report);
    assert!(answered.load(std::sync::atomic::Ordering::Relaxed), "{expected_xt}: probe must answer");
    assert_eq!(caps["xtversion"], expected_xt, "mismatch for {expected_xt}: {caps}");
    assert_eq!(caps["images"], expected_proto, "images mismatch for {expected_xt}: {caps}");
    assert_eq!(caps["hyperlinks"], true, "hyperlinks must be enabled for {expected_xt}: {caps}");
    p.send(b"\x04");
    assert!(p.wait_exit(15));
}

#[cfg(unix)]
#[test]
fn issue620_pty_ghostty_probe_overrides_stale_term_program() {
    assert_positive_probe_overrides_stale_term_program(
        "ghostty 1.0.0",
        b"\x1bP>|ghostty 1.0.0\x1b\\\x1b[3;1R\x1b[?62;22c",
        "kitty",
    );
}

#[cfg(unix)]
#[test]
fn issue620_pty_wezterm_probe_overrides_stale_term_program() {
    assert_positive_probe_overrides_stale_term_program(
        "WezTerm 20240203",
        b"\x1bP>|WezTerm 20240203\x1b\\\x1b[3;1R\x1b[?65;4;22c",
        "kitty",
    );
}

#[cfg(unix)]
#[test]
fn issue620_pty_iterm2_probe_overrides_stale_term_program() {
    assert_positive_probe_overrides_stale_term_program(
        "iTerm2 3.5.0",
        b"\x1bP>|iTerm2 3.5.0\x1b\\\x1b[3;1R\x1b[?1;2c",
        "iterm2",
    );
}

#[cfg(unix)]
#[test]
fn issue620_pty_warp_probe_overrides_stale_term_program() {
    assert_positive_probe_overrides_stale_term_program(
        "WarpTerminal 1.0",
        b"\x1bP>|WarpTerminal 1.0\x1b\\\x1b[3;1R\x1b[?62;22c",
        "kitty",
    );
}

/// Real-binary PTY verification for #621: `mare.ui.image{ path = fifo }` renders placeholder
/// cleanly without blocking the TUI render thread.
#[cfg(unix)]
#[test]
fn issue621_pty_non_regular_fifo_image_renders_without_blocking() {
    let cmd = MareCmd::new()
        .arg("--no-session")
        .no_term_probe()
        .faux(json!([]))
        .setup("images_protocol = 'kitty'")
        .env("TERM", "xterm-256color")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .env_remove("ZELLIJ");
    let fifo = cmd.work_path().join("pipe.png");
    let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let mut p = cmd.pty(100, 24);
    p.wait_screen("startup", |s| s.contains(INPUT_BOX));
    let lua_cmd =
        format!("/lua mare.ui.overlay('FifoCheck', mare.ui.image({{ path = {:?} }}))", fifo.to_string_lossy());
    p.prompt(&lua_cmd, "FIFO ui.image overlay opened", |s| s.contains("FifoCheck") && s.contains("[image: pipe.png]"));
    p.wait_screen("FIFO ui.image placeholder without blocking", |s| {
        s.contains("FifoCheck") && s.contains("[image: pipe.png]")
    });
    let close_mark = p.bytes().len();
    p.send(b"q");
    p.wait_raw("overlay closed frame", |raw| {
        raw.len() > close_mark && raw[close_mark..].windows(8).any(|w| w == b"\x1b[?2026l")
    });
    p.wait_screen("overlay closed", |s| {
        !s.contains("╭─ FifoCheck") && !s.contains("[image: pipe.png]") && s.contains(INPUT_BOX)
    });
    p.send(b"\x04");
    assert!(p.wait_exit(15));
}

/// Real-binary PTY verification for #622: `TMUX_PANE` alone (with empty `TMUX`/`STY`/`ZELLIJ`)
/// enables `tmux` restrictions while preserving `scroll_region`, and triggers `/terminal-setup` tmux guide.
#[cfg(unix)]
#[test]
fn issue622_pty_tmux_pane_only_enables_mux_caps_and_terminal_setup() {
    let cmd = MareCmd::new()
        .arg("--no-session")
        .no_term_probe()
        .faux(json!([]))
        .env("TERM_PROGRAM", "ghostty")
        .env("TERM", "xterm-256color")
        .env("KITTY_WINDOW_ID", "1")
        .env("TMUX", "")
        .env("TMUX_PANE", "%0")
        .env("STY", "")
        .env("ZELLIJ", "");
    let (cmd, caps_report) = cmd.report("ui/caps");
    let mut p = cmd.pty(100, 24);
    let caps = p.wait_file(&caps_report);
    assert_eq!(caps["multiplexer"], "tmux", "TMUX_PANE alone must report tmux: {caps}");
    assert_eq!(caps["images"], "none", "tmux must disable images: {caps}");
    assert_eq!(caps["hyperlinks"], false, "tmux must disable hyperlinks: {caps}");
    assert_eq!(caps["scroll_region"], true, "empty ZELLIJ must keep scroll_region enabled: {caps}");
    p.wait_screen("startup", |s| s.contains(INPUT_BOX));
    p.send(b"/terminal-setup");
    p.wait_screen("terminal-setup completion", |s| s.contains("/terminal-setup") && s.contains("1/1"));
    p.send(b"\r");
    p.wait_screen("terminal setup shows tmux diagnostics", |s| {
        s.contains("Terminal setup") && s.contains("multiplexer") && s.contains("tmux") && s.contains("extended-keys")
    });
    p.send(b"\x1b");
    p.wait_screen("terminal setup closed", |s| !s.contains("Terminal setup"));
    p.send(b"\x04");
    assert!(p.wait_exit(15));
}

/// Real-binary PTY verification for #622: empty `TMUX=""`, `ZELLIJ=""`, `STY=""` are treated as
/// unset across `ui/caps` (`multiplexer`, `images`, `hyperlinks`, `scroll_region`).
#[cfg(unix)]
#[test]
fn issue622_pty_empty_mux_vars_preserve_ghostty_caps_and_scroll_region() {
    let cmd = MareCmd::new()
        .arg("--no-session")
        .no_term_probe()
        .faux(json!([]))
        .env("TERM_PROGRAM", "ghostty")
        .env("TERM", "xterm-256color")
        .env("TMUX", "")
        .env("ZELLIJ", "")
        .env("STY", "")
        .env_remove("TMUX_PANE");
    let (cmd, caps_report) = cmd.report("ui/caps");
    let mut p = cmd.pty(100, 24);
    let caps = p.wait_file(&caps_report);
    assert_eq!(caps["multiplexer"], "", "empty mux vars must report no mux: {caps}");
    assert_eq!(caps["images"], "kitty", "ghostty with empty mux vars must report kitty: {caps}");
    assert_eq!(caps["hyperlinks"], true, "ghostty with empty mux vars must report hyperlinks: {caps}");
    assert_eq!(caps["scroll_region"], true, "empty ZELLIJ must keep scroll_region enabled: {caps}");
    p.send(b"\x04");
    assert!(p.wait_exit(15));
}

/// Real-binary PTY verification for #622: stacked `ZELLIJ` + `TMUX` combines restrictions
/// (`scroll_region = false`, `images = "none"`, `hyperlinks = false`), surfaces tmux setup
/// guidance, and stays conservative on active escape targets (never emits `modifyOtherKeys` or
/// `DCS tmux;` passthrough while `ZELLIJ` is active).
#[cfg(unix)]
#[test]
fn issue622_pty_stacked_zellij_and_tmux_caps_and_setup_are_consistent() {
    let (answered, responder) = spawn_xtversion_responder(b"\x1bP>|foot(1.16)\x1b\\\x1b[3;1R\x1b[?62;22c");
    let cmd = MareCmd::new()
        .arg("--no-session")
        .faux(json!([]))
        .env("TERM_PROGRAM", "ghostty")
        .env("TERM", "xterm-256color")
        .env("KITTY_WINDOW_ID", "1")
        .env("ZELLIJ", "0")
        .env("TMUX", "/tmp/tmux-1000/default,123,0")
        .env("TMUX_PANE", "%0")
        .env_remove("STY")
        .respond(responder);
    let (cmd, caps_report) = cmd.report("ui/caps");
    let mut p = cmd.pty(100, 24);
    let caps = p.wait_file(&caps_report);
    assert!(answered.load(std::sync::atomic::Ordering::Relaxed), "probe must have answered");
    assert_eq!(caps["multiplexer"], "zellij", "primary mux identity must be zellij: {caps}");
    assert_eq!(caps["scroll_region"], false, "zellij in stack must disable scroll_region: {caps}");
    assert_eq!(caps["images"], "none", "stacked mux must disable images: {caps}");
    assert_eq!(caps["hyperlinks"], false, "stacked mux must disable hyperlinks: {caps}");
    p.wait_screen("startup", |s| s.contains(INPUT_BOX));
    p.prompt(
        "/lua mare.ui.notify_os('stacked_mux_check', { protocol = 'osc9' })",
        "direct OSC 9 notification without DCS tmux",
        |s| s.contains("\x1b]9;mare: stacked_mux_check\x07"),
    );
    let raw = p.text();
    assert!(!raw.contains("\x1b[>4;2m"), "stacked ZELLIJ+TMUX must not emit tmux modifyOtherKeys:\n{raw:?}");
    assert!(!raw.contains("\x1bPtmux;"), "stacked ZELLIJ+TMUX must not wrap notify in DCS tmux:\n{raw:?}");
    p.send(b"/terminal-setup");
    p.wait_screen("terminal-setup completion", |s| s.contains("/terminal-setup") && s.contains("1/1"));
    p.send(b"\r");
    p.wait_screen("terminal setup shows zellij mux and tmux extended-keys guidance", |s| {
        s.contains("Terminal setup") && s.contains("zellij") && s.contains("extended-keys") && s.contains("Ctrl+B")
    });
    p.send(b"\x1b");
    p.wait_screen("terminal setup closed", |s| !s.contains("Terminal setup"));
    p.send(b"\x04");
    assert!(p.wait_exit(15));
}

/// Real-binary PTY verification for #286: pressing Ctrl+T while a tool approval is pending opens
/// the transcript overlay without dropping or auto-answering the approval, lets the user scroll
/// history, and returning to the approval preserves the selected option and completes the tool.
#[cfg(unix)]
#[test]
fn pty_approval_allows_transcript_inspection_and_returns_to_pending_approval() {
    let mut history = String::new();
    for i in 1..=35 {
        use std::fmt::Write as _;
        let _ = writeln!(history, "EARLY_PTY_ROW_{i:02}\n");
    }
    let script = json!([
        { "text": history },
        { "tool_calls": [{ "name": "write", "arguments": { "path": "pty_ok.txt", "content": "PTY_OK" } }] },
        { "text": "PTY_APPROVAL_DONE" }
    ]);
    let mut p = start_pty(
        script,
        false,
        "reduce_motion = true, terminal = { alternate_screen = \"never\" }, plugins = { permissions = { enabled = true, preset = \"read-only\" } }",
        "",
        &[],
    );
    p.wait_text("startup UI", |s| s.contains(INPUT_BOX));
    p.prompt("seed history", "history printed", |s| screen(s).contains("EARLY_PTY_ROW_35"));
    p.wait_screen("seed history settled", |s| s.contains("EARLY_PTY_ROW_35") && s.contains("Ask mare anything"));

    p.send(b"write pty_ok.txt\r");
    p.wait_screen("approval modal visible", |s| s.contains("Allow write?") && s.contains("1 of 5"));
    p.send(b"\x1b[B"); // Down -> 2 of 5 ("Allow this exact call for this session (a)")
    p.wait_screen("selection moved to 2 of 5", |s| s.contains("2 of 5"));

    let mark = p.bytes().len();
    p.send(b"\x14"); // Ctrl+T
    p.wait_raw("alt-screen transcript opened", |bytes| String::from_utf8_lossy(&bytes[mark..]).contains("\x1b[?1049h"));
    p.wait_screen("transcript opened without approval covering it", |s| {
        s.contains("EARLY_PTY_ROW_35") && !s.contains("Allow write?")
    });

    p.send(b"g");
    p.wait_screen("scrolled to top of transcript", |s| {
        s.contains("Transcript (expanded)") && s.contains("EARLY_PTY_ROW_01")
    });

    let close_mark = p.bytes().len();
    p.send(b"q");
    p.wait_raw("alt-screen closed back to main screen", |bytes| {
        String::from_utf8_lossy(&bytes[close_mark..]).contains("\x1b[?1049l")
    });
    p.wait_screen("pending approval restored with selection 2 of 5", |s| {
        s.contains("Allow write?") && s.contains("2 of 5") && !s.contains("Transcript (expanded)")
    });
    assert!(p.running());

    // Confirm preserved choice 2 with Enter.
    p.send(b"\r");
    p.wait_screen("tool executed after confirming returned approval", |s| {
        s.contains("PTY_APPROVAL_DONE") && s.contains("Ask mare anything")
    });
    p.send(b"\x04");
    p.wait_exit(15);
}

/// Real-binary PTY verification for #288: Ctrl+D on an empty side editor (both idle and during an
/// active side turn) does not exit Mare, while Ctrl+D on the idle empty main input exits cleanly.
#[cfg(unix)]
#[test]
fn pty_ctrl_d_while_side_owns_input_keeps_mare_alive() {
    let slow_side = "SIDE_PTY_CHUNK ".repeat(40);
    let script = json!([
        { "text": slow_side, "delay_ms": 40 }
    ]);
    let mut p = start_pty(script, false, "reduce_motion = true", "", &[]);
    p.wait_text("startup UI", |s| s.contains("Ask mare anything"));

    // 1. Idle side conversation with empty editor & idle parent: Ctrl+D must keep Mare alive.
    p.prompt("/side", "side conversation open", |s| screen(s).contains("SIDE · Esc / /side back"));
    p.send(b"\x04");
    p.wait_screen("idle side closed on Ctrl+D", |s| !s.contains("SIDE · Esc") && s.contains("Ask mare anything"));
    assert!(p.running(), "Ctrl+D in idle side conversation must not quit Mare");

    // 2. Active streaming side turn with empty editor & idle parent: Ctrl+D must keep Mare alive.
    p.prompt("/side explain slowly", "active side turn streaming", |s| {
        let sc = screen(s);
        sc.contains("SIDE · Esc / /side back") && sc.contains("SIDE_PTY_CHUNK")
    });
    p.send(b"\x04");
    p.wait_screen("active side closed on Ctrl+D without quitting", |s| {
        !s.contains("SIDE · Esc") && s.contains("Ask mare anything")
    });
    assert!(p.running(), "Ctrl+D during active side turn must not quit Mare");

    // 3. Back on idle empty main editor: Ctrl+D exits Mare normally.
    p.send(b"\x04");
    p.wait_exit(15);
}

/// Real-binary PTY verification for #207: pasting a clipboard image in a Wayland session attaches
/// via format-aware `wl-paste` (including JPEG), and in WSLg falls back to `powershell.exe` when
/// Wayland holds no image.
#[cfg(target_os = "linux")]
#[test]
fn issue207_pty_wayland_and_wsl_clipboard_image_paste() {
    use std::os::unix::fs::PermissionsExt;

    let stub_dir = tempfile::tempdir().unwrap();
    let jpeg_path = stub_dir.path().join("clip.jpg");
    let mut jpeg_bytes = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(6, 4, image::Rgb([15, 25, 35])))
        .write_to(&mut std::io::Cursor::new(&mut jpeg_bytes), image::ImageFormat::Jpeg)
        .unwrap();
    std::fs::write(&jpeg_path, &jpeg_bytes).unwrap();

    let png_path = stub_dir.path().join("win.png");
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(5, 3, image::Rgba([10, 20, 30, 255])))
        .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();
    std::fs::write(&png_path, &png_bytes).unwrap();

    let wl_paste = stub_dir.path().join("wl-paste");
    std::fs::write(
        &wl_paste,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--list-types\" ]; then\n\
               if [ \"${{MARE_PTY_207_EMPTY_WAYLAND:-}}\" = \"1\" ]; then\n\
                 printf 'text/plain;charset=utf-8\\n'\n\
                 exit 0\n\
               fi\n\
               printf 'text/plain;charset=utf-8\\nimage/jpeg\\n'\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"--no-newline\" ] && [ \"$2\" = \"--type\" ] && [ \"$3\" = \"image/jpeg\" ]; then\n\
               cat '{}'\n\
               exit 0\n\
             fi\n\
             exit 1\n",
            jpeg_path.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wl_paste, std::fs::Permissions::from_mode(0o755)).unwrap();

    let powershell = stub_dir.path().join("powershell.exe");
    std::fs::write(&powershell, format!("#!/bin/sh\ncat '{}'\n", png_path.display())).unwrap();
    std::fs::set_permissions(&powershell, std::fs::Permissions::from_mode(0o755)).unwrap();

    let path_env = format!("{}:{}", stub_dir.path().display(), std::env::var("PATH").unwrap_or_default());

    // 1. Wayland format-aware JPEG paste via empty bracketed paste.
    let mut p_wayland = MareCmd::new()
        .arg("--no-session")
        .no_term_probe()
        .faux(json!([]))
        .env("PATH", &path_env)
        .env("WAYLAND_DISPLAY", "wayland-pty-207")
        .env_remove("DISPLAY")
        .env_remove("WSL_DISTRO_NAME")
        .env_remove("WSL_INTEROP")
        .env_remove("MARE_PTY_207_EMPTY_WAYLAND")
        .pty(100, 24);
    p_wayland.wait_screen("wayland startup", |s| s.contains(INPUT_BOX));
    p_wayland.send(b"\x1b[200~\x1b[201~");
    p_wayland.wait_screen("wayland JPEG image attached", |s| s.contains("[Image #1]"));
    p_wayland.send(b"\x15");
    p_wayland.wait_screen("wayland input cleared", |s| !s.contains("[Image #1]"));
    p_wayland.send(b"\x04");
    assert!(p_wayland.wait_exit(15));

    // 2. WSLg fallback to Windows clipboard via powershell.exe when Wayland holds no image.
    let mut p_wslg = MareCmd::new()
        .arg("--no-session")
        .no_term_probe()
        .faux(json!([]))
        .env("PATH", &path_env)
        .env("WAYLAND_DISPLAY", "wayland-pty-207")
        .env("WSL_DISTRO_NAME", "Ubuntu")
        .env("MARE_PTY_207_EMPTY_WAYLAND", "1")
        .env_remove("DISPLAY")
        .pty(100, 24);
    p_wslg.wait_screen("wslg startup", |s| s.contains(INPUT_BOX));
    p_wslg.send(b"\x16");
    p_wslg.wait_screen("wslg Windows PNG image attached", |s| s.contains("[Image #1]"));
    p_wslg.send(b"\x15");
    p_wslg.wait_screen("wslg input cleared", |s| !s.contains("[Image #1]"));
    p_wslg.send(b"\x04");
    assert!(p_wslg.wait_exit(15));
}

#[cfg(unix)]
#[test]
fn completion_notification_emits_osc_without_focus_reports_and_suppresses_when_focused() {
    let slow_turn3 = format!("TURN3_BEGIN_{}_TURN3_END", ".".repeat(120));
    let script = json!([
        { "text": "TURN1_REPLY" },
        { "text": "TURN2_REPLY" },
        { "text": slow_turn3, "delay_ms": 50 },
    ]);
    let mut p = MareCmd::new()
        .faux(script)
        .setup(
            "reduce_motion = true, plugins = { notify = { enabled = true, min_turn_ms = 0, dedupe_ms = 0, only_unfocused = true, protocol = \"osc9\" } }",
        )
        .no_term_probe()
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .pty(100, 30);

    p.wait_screen("startup UI", |s| s.contains(INPUT_BOX) && s.contains("Ask mare anything"));
    let startup_raw = p.text();
    assert!(startup_raw.contains("\x1b[?1004h"), "mare must enable focus reporting on Unix PTY");

    // Turn 1: terminal never sends CSI I or CSI O (focus unknown); completion must still emit OSC 9.
    let mark1 = p.bytes().len();
    p.prompt("first turn", "turn 1 reply", |s| screen(s).contains("TURN1_REPLY"));
    p.wait_raw("turn 1 OSC 9 completion notification", |bytes| {
        String::from_utf8_lossy(&bytes[mark1..]).contains("\x1b]9;")
    });
    let turn1_raw = String::from_utf8_lossy(&p.bytes()[mark1..]).into_owned();
    assert!(turn1_raw.contains("\x1b]9;mare: done\x07"), "expected OSC 9 done notification on turn 1: {turn1_raw:?}");
    p.wait_screen("turn 1 settled", |s| s.contains("TURN1_REPLY") && s.contains("Ask mare anything"));

    // Turn 2: send FocusIn (\x1b[I), confirm event loop processed it, then complete turn 2 -> suppressed.
    p.send(b"\x1b[I");
    p.prompt("/lua mare.ui.notify('FOCUS_' .. 'NOW=' .. tostring(mare.ui.focused()))", "focus state printed", |s| {
        screen(s).contains("FOCUS_NOW=true")
    });
    p.wait_screen("idle before turn 2", |s| s.contains("Ask mare anything"));
    let mark2 = p.bytes().len();
    p.prompt("second turn", "turn 2 reply", |s| screen(s).contains("TURN2_REPLY"));
    p.wait_screen("turn 2 settled", |s| s.contains("TURN2_REPLY") && s.contains("Ask mare anything"));
    // sleep-ok: brief settle window verifying no asynchronous OSC 9 notification arrives while focused
    std::thread::sleep(Duration::from_millis(200));
    let turn2_raw = String::from_utf8_lossy(&p.bytes()[mark2..]).into_owned();
    assert!(!turn2_raw.contains("\x1b]9;"), "OSC 9 must be suppressed while focused: {turn2_raw:?}");

    // Turn 3: submit prompt 3, lose focus mid-turn via FocusOut (\x1b[O), and assert OSC 9 is emitted again.
    let mark3 = p.bytes().len();
    p.prompt("third turn", "turn 3 started streaming", |s| screen(s).contains("TURN3_BEGIN_"));
    p.send(b"\x1b[O");
    p.wait_screen("turn 3 finished", |s| s.contains("TURN3_END") && s.contains("Ask mare anything"));
    p.wait_raw("turn 3 OSC 9 completion notification after FocusOut", |bytes| {
        String::from_utf8_lossy(&bytes[mark3..]).contains("\x1b]9;")
    });
    let turn3_raw = String::from_utf8_lossy(&p.bytes()[mark3..]).into_owned();
    assert!(
        turn3_raw.contains("\x1b]9;mare: done\x07"),
        "expected OSC 9 done notification after FocusOut: {turn3_raw:?}"
    );

    p.send(b"\x04");
    assert!(p.wait_exit(15));
}

/// Real-binary PTY verification for #1103: default startup (`terminal.alternate_screen = "auto"`)
/// enters the alternate screen and enables SGR mouse reporting, restores both cleanly on exit,
/// and `--no-alt-screen` stays on the primary screen.
#[cfg(unix)]
#[test]
fn fullscreen_default_enters_and_restores_alt_screen_and_no_alt_screen_opts_out() {
    let mut p = start_pty(json!([]), false, "", "", &[]);
    p.wait_text("fullscreen startup composer", |s| s.contains(INPUT_BOX));
    let startup = p.text();
    assert!(startup.contains("\x1b[?1049h"), "default TUI should enter alternate screen: {:?}", tail(&startup, 400));
    assert!(
        startup.contains("\x1b[?1002h\x1b[?1006h"),
        "default fullscreen TUI should enable SGR drag/wheel mouse: {:?}",
        tail(&startup, 400)
    );
    p.send(b"\x04");
    assert!(p.wait_exit(15));
    let restore = tail(&p.text(), 800);
    assert!(restore.contains("\x1b[?1049l"), "exit must leave alternate screen: {restore:?}");
    assert!(
        restore.contains("\x1b[?1006l") && restore.contains("\x1b[?1002l"),
        "exit must disable SGR mouse reporting: {restore:?}"
    );

    let mut inline = MareCmd::new().faux(json!([])).args(["--no-alt-screen"]).no_term_probe().pty(100, 24);
    inline.wait_text("inline startup composer", |s| s.contains(INPUT_BOX));
    let inline_out = inline.text();
    assert!(
        !inline_out.contains("\x1b[?1049h"),
        "--no-alt-screen must stay on the primary screen: {:?}",
        tail(&inline_out, 400)
    );
    inline.send(b"\x04");
    assert!(inline.wait_exit(15));
}
