//! SPEC §8 TUI e2e, floor layer: the real `mare` binary in a pseudo-terminal (mare's own
//! `mare_binding::platform::Terminal`, the one the `pty` primitive runs programs on), after
//! pi `packages/tui/test/exit-restore.test.ts` — only what needs a real process: the terminal is
//! restored on exit, a hangup exits with the session on disk, and Ctrl+C's two levels.
//!
//! Unix: openpty. Windows: a ConPTY (the same `Terminal`, created by mare itself); closing it is
//! the hangup (its console's clients get CTRL_CLOSE_EVENT). ConPTY renders the console's buffer
//! instead of passing mare's bytes through, so byte-level checks differ per platform (marked).

use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mare_binding::platform::{Terminal, TerminalCommand};
use serde_json::{Value, json};

use crate::common::*;

const INPUT_BOX: &str = "╰";

struct Pty {
    /// the master (Windows: the pseudoconsole) and the child; on Unix `hang_up` closes the master
    /// fd while keeping `term` so `mare-pty-wait` remains the sole reaper (Windows drops it and
    /// checks the job).
    term: Option<Terminal>,
    pid: u32,
    /// exit success, once the child was reaped
    exited: Option<bool>,
    writer: Option<Box<dyn Write + Send>>,
    out: Arc<Mutex<Vec<u8>>>,
    /// tells the reader thread to drop its master fd (a hangup closes every master fd)
    #[cfg(unix)]
    stop: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
    ready_file: PathBuf,
    home: tempfile::TempDir,
    _work: tempfile::TempDir,
}

fn poll_until(secs: u64, on_timeout: impl FnOnce() -> String, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !cond() {
        assert!(Instant::now() < end, "{}", on_timeout());
        // sleep-ok: polling interval for PTY output and child state
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Pty {
    /// `mare` with a scripted faux model, in a temp MARE_HOME and workspace. With `stty_after`,
    /// a shell owns the tty (like the user's shell) and records `stty -a` after mare exits.
    fn start(script: Value, stty_after: bool) -> Self {
        Self::start_with(script, stty_after, "")
    }

    /// [`Self::start`] with extra `mare.setup` fields (Lua table body, e.g. `plugins = {…}`).
    fn start_with(script: Value, stty_after: bool, setup: &str) -> Self {
        Self::start_full(script, stty_after, setup, "", &[])
    }

    /// [`Self::start_with`] plus Lua appended to init.lua and extra environment variables.
    fn start_full(script: Value, stty_after: bool, setup: &str, init_tail: &str, extra_env: &[(&str, String)]) -> Self {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cfg = home.path().join("config");
        let ready_file = home.path().join("ui-ready");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            cfg.join("init.lua"),
            format!(
                "mare.setup {{ model = \"faux/echo\", logo = false, {setup} }}\nmare.plugin(\"provider-faux\", {{ script_json = [==[{script}]==] }}); mare.on(\"ui/ready\", function() mare.fs.write([==[{ready}]==], \"ready\") end)\n{init_tail}",
                ready = ready_file.display()
            ),
        )
        .unwrap();
        let (prog, args) = if stty_after {
            let script = "\"$0\"; stty -a > \"$1\"";
            let stty = stty_file(home.path()).to_string_lossy().into_owned();
            ("sh", vec!["-c".to_string(), script.to_string(), mare_bin().to_string(), stty])
        } else {
            (mare_bin(), vec![])
        };
        // the whole environment is given (nothing is inherited)
        let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
            .filter(|(k, _)| !matches!(k.to_str(), Some("MARE_HOME" | "TERM" | "MARE_NO_TERM_PROBE")))
            .collect();
        env.push(("MARE_HOME".into(), home.path().into()));
        // The parent owns temp resources even when the child is forcibly killed.
        let tmp = home.path().join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        for name in ["TMPDIR", "TMP", "TEMP"] {
            env.retain(|(key, _)| key != name);
            env.push((name.into(), tmp.as_os_str().into()));
        }
        env.push(("TERM".into(), "xterm-256color".into()));
        // no startup probe: nothing answers it in a bare pty (it would just wait out its deadline)
        env.push(("MARE_NO_TERM_PROBE".into(), "1".into()));
        // NOTE (M11-LANG pty.rs compatibility): any `MARE_*` env filter (such as `!k.starts_with("MARE_")`
        // in extracted PTY drivers) strips `MARE_TEST_OFFLINE`, so `MARE_TEST_OFFLINE=1` MUST be
        // explicitly re-injected after filtering unless `MARE_TEST_ALLOW_LIVE=1`.
        if std::env::var("MARE_TEST_ALLOW_LIVE").as_deref() != Ok("1") {
            env.retain(|(name, _)| name != "MARE_TEST_OFFLINE");
            env.push(("MARE_TEST_OFFLINE".into(), "1".into()));
        }
        for (k, v) in extra_env {
            env.retain(|(name, _)| name.to_str() != Some(k));
            env.push((k.into(), v.into()));
        }
        let cwd = work.path().to_string_lossy().into_owned();
        let (term, mut reader, writer) =
            Terminal::spawn(TerminalCommand { prog, args: &args, cwd: &cwd, env, cols: 100, rows: 30 }).unwrap();
        let out = Arc::new(Mutex::new(Vec::new()));
        let sink = out.clone();
        #[cfg(unix)]
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let stop2 = stop.clone();
        #[cfg(unix)]
        let fd = term.as_raw_fd();
        #[cfg(unix)]
        let reader_thread = std::thread::spawn(move || {
            // poll with a timeout (not a blocking read) so the test can make this thread drop its
            // master fd and produce a real hangup
            let mut buf = [0u8; 8192];
            while !stop2.load(Ordering::Relaxed) {
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                // SAFETY: one valid pollfd for the master fd, which the terminal keeps open until
                // a hangup has stopped this thread
                let n = unsafe { libc::poll(&mut pfd, 1, 50) };
                if n <= 0 {
                    continue;
                }
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });
        // a blocking read: the output pipe ends (EOF) once the pseudoconsole is closed, and it
        // must keep being drained meanwhile (closing waits for the console's last output)
        #[cfg(windows)]
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });
        Self {
            pid: term.pid(),
            term: Some(term),
            exited: None,
            writer: Some(writer),
            out,
            #[cfg(unix)]
            stop,
            reader: Some(reader_thread),
            ready_file,
            home,
            _work: work,
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
    }

    fn wait_for(&self, what: &str, f: impl Fn(&str) -> bool) {
        poll_until(
            60,
            || format!("timed out waiting for {what}; output tail: {:?}", tail(&self.text(), 600)),
            || f(&self.text()),
        );
    }

    /// Wait for `ui/ready` (startup settled) and the rendered input box.
    fn wait_ready(&self) {
        self.wait_for("the ui/ready event", |_| self.ready_file.exists());
        self.wait_for("the input box", |s| s.contains(INPUT_BOX));
    }

    /// Type `text` and press Enter until `sent` shows: Enter while startup is still in progress
    /// sends nothing and keeps the text in the input box (pi `handleStartupSubmit`), so it is
    /// pressed again until the prompt goes.
    fn prompt(&mut self, text: &str, what: &str, sent: impl Fn(&str) -> bool) {
        self.send(text.as_bytes());
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            self.send(b"\r");
            let retry = Instant::now() + Duration::from_millis(500);
            while Instant::now() < retry {
                if sent(&self.text()) {
                    return;
                }
                // sleep-ok: polling interval between startup-submit retries
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(Instant::now() < end, "timed out waiting for {what}; output tail: {:?}", tail(&self.text(), 600));
        }
    }

    fn send(&mut self, b: &[u8]) {
        let w = self.writer.as_mut().expect("terminal still open");
        w.write_all(b).unwrap();
        w.flush().unwrap();
    }

    /// The terminal goes away: every master fd is closed (the kernel hangs up the session).
    /// Unix keeps `self.term` (with its master fd closed) so `try_exit` / `Drop` still read the
    /// exit status recorded by `mare-pty-wait` instead of racing `waitpid`.
    /// Windows: the pseudoconsole is closed (its clients get CTRL_CLOSE_EVENT) while the reader
    /// still drains it, then the reader sees the output end.
    fn hang_up(&mut self) {
        #[cfg(unix)]
        {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.reader.take() {
                let _ = t.join();
            }
            self.writer.take();
            if let Some(t) = &mut self.term {
                t.hang_up();
            }
        }
        #[cfg(windows)]
        {
            self.writer.take();
            self.term.take();
            if let Some(t) = self.reader.take() {
                let _ = t.join();
            }
        }
    }

    /// Whether mare is still running.
    fn running(&mut self) -> bool {
        self.try_exit().is_none()
    }

    /// Exit success once mare has exited.
    fn try_exit(&mut self) -> Option<bool> {
        if self.exited.is_none() {
            self.exited = match &mut self.term {
                Some(t) => t.try_wait().unwrap().map(|code| code == 0),
                // the dropped terminal closed the process handle: only whether its job (the
                // whole tree) has emptied is left, not the exit code
                #[cfg(windows)]
                None => (!mare_binding::platform::tree_alive(Some(self.pid))).then_some(true),
                #[cfg(unix)]
                None => unreachable!("unix keeps Terminal after hang_up to query mare-pty-wait"),
            };
        }
        self.exited
    }

    /// Wait for the process to exit (deadline), returning its success.
    fn wait_exit(&mut self, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(ok) = self.try_exit() {
                return ok;
            }
            if Instant::now() > end {
                if let Some(t) = &mut self.term {
                    let _ = t.kill();
                } else {
                    mare_binding::platform::signal_tree(Some(self.pid), mare_binding::platform::Signal::Kill);
                }
                panic!("mare did not exit; output tail: {:?}", tail(&self.text(), 600));
            }
            // sleep-ok: polling interval waiting for child exit
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Stop the child before joining the reader or deleting its cwd and private temp.
        if self.exited.is_none() {
            if let Some(term) = &mut self.term {
                if let Err(error) = term.kill() {
                    eprintln!("PTY fixture kill {}: {error}", self.pid);
                }
            } else {
                mare_binding::platform::signal_tree(Some(self.pid), mare_binding::platform::Signal::Kill);
            }
        }
        self.hang_up();
        #[cfg(unix)]
        if self.exited.is_none()
            && let Some(term) = &mut self.term
        {
            let _ = term.wait();
        }
        for dir in [&self.home, &self._work] {
            if let Err(error) = std::fs::remove_dir_all(dir.path()) {
                let message = format!("PTY fixture cleanup {}: {error}", dir.path().display());
                if std::thread::panicking() {
                    eprintln!("{message}");
                } else {
                    panic!("{message}");
                }
            }
        }
    }
}

fn stty_file(home: &Path) -> PathBuf {
    home.join("stty-after")
}

fn tail(s: &str, n: usize) -> String {
    let start = s.len().saturating_sub(n);
    let start = (start..s.len()).find(|&i| s.is_char_boundary(i)).unwrap_or(s.len());
    s[start..].to_string()
}

#[test]
fn quitting_restores_the_terminal() {
    // Unix: a shell owns the tty and records `stty -a` after mare exits (Windows has no stty: its
    // console mode restore is covered by `mare-tui` unit tests)
    let mut p = Pty::start(json!([]), cfg!(unix));
    p.wait_ready();
    let startup = p.text();
    p.send(b"\x04"); // Ctrl+D on an empty input quits
    p.wait_exit(15);
    // the shell recorded the tty state after mare exited: cooked again
    #[cfg(unix)]
    {
        let stty_path = stty_file(p.home.path());
        poll_until(WAIT_SECS, || format!("timed out waiting for {}", stty_path.display()), || stty_path.exists());
        let stty = std::fs::read_to_string(stty_path).unwrap_or_default();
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
    let mut p = Pty::start(json!([{ "text": "remember this answer" }]), false);
    p.wait_ready();
    p.prompt("keep me", "the answer", |s| s.contains("remember this answer"));
    p.hang_up();
    let _ = p.wait_exit(15);
    let sessions = p.home.path().join("state/sessions");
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
    let mut p = Pty::start(json!([{ "text": slow, "delay_ms": 20 }]), false);
    p.wait_ready();
    p.prompt("go slowly", "streaming", |s| s.contains("zzzzzzzz"));
    // first level: interrupts the turn — the stream stops — and mare keeps running
    p.send(b"\x03");
    let zs = |s: &str| s.matches('z').count();
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let a = zs(&p.text());
        // sleep-ok: stability window verifying z-stream stopped after Ctrl+C
        std::thread::sleep(Duration::from_millis(400));
        if zs(&p.text()) == a {
            break;
        }
        assert!(Instant::now() < end, "the stream kept going after Ctrl+C");
    }
    // the turn ended as interrupted (counting z bytes can't tell: redraws repeat them)
    p.wait_for("the interrupted closing line", |s| s.contains("interrupted"));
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
    let mut p = Pty::start_with(
        script,
        false,
        "plugins = { tools = { shell_session = \"fresh\" }, permissions = { preset = \"full-access\", untrusted_preset = \"full-access\" } }",
    );
    p.wait_ready();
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
        // sleep-ok: polling interval waiting for SLEEPPID in PTY screen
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
    p.wait_for("the stopping hint", |s| s.contains("Ctrl+C again to force"));
    assert!(alive(pid), "INT and TERM are ignored: still running");
    let forced = Instant::now();
    p.send(b"\x03");
    poll_until(
        5,
        || format!("the second Ctrl+C didn't SIGKILL the group; output tail: {:?}", tail(&p.text(), 600)),
        || !alive(pid),
    );
    let _ = forced;
    assert!(p.running(), "forcing the stop doesn't quit");
    // the killed job is reaped asynchronously: until then it still counts as running and Ctrl+D
    // rightly asks "exit and stop it?" — quit once the stopping state is over
    poll_until(
        WAIT_SECS,
        || format!("the stop never finished; screen:\n{}", screen(&p.text())),
        || !screen(&p.text()).contains("Ctrl+C again to force"),
    );
    p.send(b"\x04");
    p.wait_exit(15);
}

/// The output as the terminal shows it (for failure messages).
fn screen(out: &str) -> String {
    let mut p = vt100::Parser::new(std::num::NonZeroU16::new(30).unwrap(), std::num::NonZeroU16::new(100).unwrap(), 0);
    p.process(out.as_bytes());
    p.screen().contents()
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
        // sleep-ok: polling interval waiting for child exit after PTY close
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// SPEC §3.6 part five (Claude Code's "Settings Error" dialog before the REPL): a failing
/// init.lua asks first — the file and line, the error, three choices. Continue starts the UI with
/// prompts refused; Exit leaves with status 2.
#[test]
fn a_broken_init_lua_asks_before_the_ui() {
    let broken = "error('BROKEN config line')\n";
    let mut p = Pty::start_full(json!([]), false, "", broken, &[]);
    p.wait_for("the dialog", |s| s.contains("Config error") && s.contains("BROKEN config line"));
    let shown = p.text();
    assert!(shown.contains("init.lua has an error") && shown.contains("init.lua:3"), "{}", tail(&shown, 1500));
    assert!(!shown.contains("Ask mare anything"), "the dialog comes before the main UI");
    p.send(b"3");
    p.wait_for("the main UI", |s| s.contains("Ask mare anything"));
    p.wait_ready();
    p.prompt("hello", "the config refusal and restored draft", |s| config_refusal_restored(&screen(s)));
    // the refused text is back in the input box: one Ctrl+C clears it, two more quit
    p.send(b"\x03");
    p.wait_for("the cleared input box", |s| !screen(s).contains("│ ❯ hello "));
    p.send(b"\x03\x03");
    p.wait_exit(15);

    let mut p = Pty::start_full(json!([]), false, "", broken, &[]);
    p.wait_for("the dialog", |s| s.contains("Config error"));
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
    let mut p = Pty::start_full(json!([{ "text": "fixed and answered" }]), false, "", "error('BROKEN')\n", &env);
    p.wait_for("the dialog", |s| s.contains("Config error"));
    p.send(b"\r");
    p.wait_for("the main UI", |s| s.contains("Ask mare anything"));
    p.wait_ready();
    p.prompt("hello", "the answer", |s| s.contains("fixed and answered"));
    p.send(b"\x03\x03");
    p.wait_exit(15);
}
