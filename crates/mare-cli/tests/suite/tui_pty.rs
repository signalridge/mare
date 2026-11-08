//! SPEC §8 TUI e2e, floor layer: the real `mare` binary in a pseudo-terminal (portable-pty), after
//! pi `packages/tui/test/exit-restore.test.ts` — only what needs a real process: the terminal is
//! restored on exit, a hangup exits with the session on disk, and Ctrl+C's two levels.
//!
//! Unix only: on Windows ConPTY rewrites the output stream (the final bytes aren't what mare
//! wrote) and there is no SIGHUP / controlling-tty hangup to provoke; the Windows console
//! restore path is covered by `mare-tui` unit tests.
#![cfg(unix)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use serde_json::{Value, json};

use crate::common::*;

const INPUT_BOX: &str = "╰";

struct Pty {
    master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    out: Arc<Mutex<Vec<u8>>>,
    /// tells the reader thread to drop its master fd (a hangup closes every master fd)
    stop: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
    home: tempfile::TempDir,
    _work: tempfile::TempDir,
}

impl Pty {
    /// `mare` with a scripted faux model, in a temp MARE_HOME and workspace. With `stty_after`,
    /// a shell owns the tty (like the user's shell) and records `stty -a` after mare exits.
    fn start(script: Value, stty_after: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cfg = home.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            cfg.join("init.lua"),
            format!(
                "mare.setup {{ model = \"faux/echo\", logo = false }}\nmare.plugin(\"provider-faux\", {{ script = mare.json.decode([==[{script}]==]) }})\n"
            ),
        )
        .unwrap();
        let pty =
            native_pty_system().openpty(PtySize { rows: 30, cols: 100, pixel_width: 0, pixel_height: 0 }).unwrap();
        let mut cmd = if stty_after {
            let mut c = CommandBuilder::new("sh");
            c.args(["-c", "\"$0\"; stty -a > \"$1\"", mare_bin(), &stty_file(home.path()).to_string_lossy()]);
            c
        } else {
            CommandBuilder::new(mare_bin())
        };
        cmd.cwd(work.path());
        cmd.env("MARE_HOME", home.path());
        cmd.env("TERM", "xterm-256color");
        // no startup probe: nothing answers it in a bare pty (it would just wait out its deadline)
        cmd.env("MARE_NO_TERM_PROBE", "1");
        let child = pty.slave.spawn_command(cmd).unwrap();
        drop(pty.slave);
        let mut reader = pty.master.try_clone_reader().unwrap();
        let writer = pty.master.take_writer().unwrap();
        let out = Arc::new(Mutex::new(Vec::new()));
        let sink = out.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let fd = pty.master.as_raw_fd().expect("unix pty");
        let reader_thread = std::thread::spawn(move || {
            // poll with a timeout (not a blocking read) so the test can make this thread drop its
            // master fd and produce a real hangup
            let mut buf = [0u8; 8192];
            while !stop2.load(Ordering::Relaxed) {
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                // SAFETY: one valid pollfd for the master fd, which `reader` keeps open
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
        Self {
            master: Some(pty.master),
            writer: Some(writer),
            child,
            out,
            stop,
            reader: Some(reader_thread),
            home,
            _work: work,
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
    }

    fn wait_for(&self, what: &str, f: impl Fn(&str) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !f(&self.text()) {
            assert!(Instant::now() < end, "timed out waiting for {what}; output tail: {:?}", tail(&self.text(), 600));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn send(&mut self, b: &[u8]) {
        let w = self.writer.as_mut().expect("terminal still open");
        w.write_all(b).unwrap();
        w.flush().unwrap();
    }

    /// The terminal goes away: every master fd is closed (the kernel hangs up the session).
    fn hang_up(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
        self.writer.take();
        self.master.take();
    }

    /// Wait for the process to exit (deadline), returning its success.
    fn wait_exit(&mut self, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                return st.success();
            }
            if Instant::now() > end {
                let _ = self.child.kill();
                panic!("mare did not exit; output tail: {:?}", tail(&self.text(), 600));
            }
            std::thread::sleep(Duration::from_millis(20));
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
    let mut p = Pty::start(json!([]), true);
    p.wait_for("the input box", |s| s.contains(INPUT_BOX));
    let startup = p.text();
    p.send(b"\x04"); // Ctrl+D on an empty input quits
    p.wait_exit(15);
    // the shell recorded the tty state after mare exited: cooked again
    let end = Instant::now() + Duration::from_secs(5);
    while !stty_file(p.home.path()).exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let stty = std::fs::read_to_string(stty_file(p.home.path())).unwrap_or_default();
    let flags: Vec<&str> = stty.split_whitespace().collect();
    assert!(flags.contains(&"icanon") && flags.contains(&"echo"), "tty left in raw mode: {stty}");
    // the last bytes undo what startup enabled
    let out = p.text();
    let restore = tail(&out, 800);
    for (seq, what) in [("\x1b[?2004l", "bracketed paste off"), ("\x1b[?25h", "cursor shown")] {
        assert!(restore.contains(seq), "missing {what}: {restore:?}");
    }
    if startup.contains("\x1b[?1004h") {
        assert!(restore.contains("\x1b[?1004l"), "focus reporting left on: {restore:?}");
    }
    if startup.contains("\x1b[>") {
        assert!(restore.contains("\x1b[<"), "keyboard enhancement flags not popped: {restore:?}");
    }
}

#[test]
fn a_hangup_exits_with_the_session_on_disk() {
    let mut p = Pty::start(json!([{ "text": "remember this answer" }]), false);
    p.wait_for("the input box", |s| s.contains(INPUT_BOX));
    p.send(b"keep me\r");
    p.wait_for("the answer", |s| s.contains("remember this answer"));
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
    p.wait_for("the input box", |s| s.contains(INPUT_BOX));
    p.send(b"go slowly\r");
    p.wait_for("streaming", |s| s.contains("zzzzzzzz"));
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
    assert!(zs(&p.text()) < 3000, "interrupted before the whole answer streamed");
    assert!(p.child.try_wait().unwrap().is_none(), "one Ctrl+C must not quit");
    // second level: on an empty input, Ctrl+C twice quits
    p.send(b"\x03");
    p.send(b"\x03");
    p.wait_exit(15);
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
