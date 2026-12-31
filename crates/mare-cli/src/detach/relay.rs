//! The relay: connects the user's terminal to a worker's attach socket. It starts no host, reads
//! no configuration and interprets no keys.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use mare_tui::tty;

use super::frame::{
    self, BgStatus, Decoder, Frame, Hello, Info, PURPOSE_ATTACH, PURPOSE_BG_STATUS, PURPOSE_QUERY, PURPOSE_STOP, Size,
};

const CHUNK: usize = 16 * 1024;
/// `mare bg attach`: there is no such session, or this terminal can't be used.
const NOT_FOUND: i32 = 2;
/// How long to keep checking after the connection drops: a killed worker closes the accepted
/// connection before its listening socket.
const DEATH_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
const DEATH_POLL: std::time::Duration = std::time::Duration::from_millis(20);
/// How long a `query` waits for the worker's snapshot reply.
const QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// How long `mare bg stop` waits for the worker's graceful shutdown to send `exit`.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The size of this process's terminal, or `fallback_cols`x`fallback_rows` when it does not say.
pub(super) fn terminal_size_or(fallback_cols: u16, fallback_rows: u16) -> Size {
    match tty::open().and_then(|()| tty::window_size()) {
        Ok(ws) => Size {
            cols: ws.cols,
            rows: ws.rows,
            xpixel: ws.pixel_width.unwrap_or(0),
            ypixel: ws.pixel_height.unwrap_or(0),
        },
        Err(_) => Size { cols: fallback_cols, rows: fallback_rows, ..Size::default() },
    }
}

/// The size of this process's terminal, or a usual one when the terminal does not say.
pub(super) fn terminal_size() -> Size {
    terminal_size_or(100, 40)
}

/// `mare bg attach PID`.
pub(super) fn attach(pid: u32) -> i32 {
    use std::io::IsTerminal;
    if std::env::var(super::SELF_ENV).is_ok_and(|own| own == pid.to_string()) {
        eprintln!("mare: cannot attach a session to itself");
        return NOT_FOUND;
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        eprintln!("mare: `mare bg attach` needs a terminal");
        return NOT_FOUND;
    }
    match connect(pid) {
        Ok(stream) => run(stream, pid),
        Err(e) => {
            match e.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                    eprintln!("mare: no detachable session with pid {pid}");
                }
                _ => eprintln!("mare: cannot attach to {pid}: {e}"),
            }
            NOT_FOUND
        }
    }
}

/// Connect to the worker `pid`. The socket a killed worker left behind is removed.
pub(super) fn connect(pid: u32) -> io::Result<UnixStream> {
    connect_socket(&super::socket_path(pid), pid)
}

/// Connect to `path` for worker `pid`, removing a stale socket whose process is gone.
/// Never sends any signal other than signal 0 (existence check).
pub(super) fn connect_socket(path: &Path, pid: u32) -> io::Result<UnixStream> {
    let connected = connect_to(path);
    if connected.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
        // SAFETY: signal 0 only asks whether the process exists.
        && unsafe { libc::kill(pid as libc::pid_t, 0) } == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        let _ = std::fs::remove_file(path);
    }
    connected
}

/// Format a failed `query` error for users: timeouts say the session did not answer instead of
/// leaking a raw OS error like `Resource temporarily unavailable (os error 11)`.
pub(super) fn format_query_error(pid: u32, err: &io::Error) -> String {
    if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
        format!("background session {pid} did not answer")
    } else {
        format!("could not query background session {pid}: {err}")
    }
}

/// Query a worker's info snapshot from `path` (does not touch the worker's terminal or Lua).
/// Returns `Ok(None)` when the socket disappeared or was stale and pruned.
pub(super) fn query_socket(path: &Path, pid: u32) -> io::Result<Option<Info>> {
    let mut stream = match connect_socket(path, pid) {
        Ok(stream) => stream,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => return Ok(None),
        Err(e) => return Err(e),
    };
    let deadline = std::time::Instant::now() + QUERY_TIMEOUT;
    stream.set_write_timeout(Some(QUERY_TIMEOUT))?;
    let hello = Frame::Hello(Hello {
        v: frame::VERSION,
        purpose: PURPOSE_QUERY.into(),
        size: Size::default(),
        takeover: false,
        term_env: None,
        ssh_auth_sock: None,
    })
    .encode();
    stream.write_all(&hello)?;
    let mut decoder = Decoder::default();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(frame) = decoder.next()? {
            return match frame {
                Frame::Info(info) => Ok(Some(info)),
                Frame::Refused(r) => {
                    Err(io::Error::other(format!("refused ({}) [worker version {}]", r.reason, r.version)))
                }
                _ => continue,
            };
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "query timed out"));
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut buf) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed before replying")),
            Ok(n) => decoder.feed(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Query a worker's `--bg` startup/prompt status from `path` (does not touch the worker's terminal
/// or Lua). Returns `Ok(None)` when the socket disappeared or was stale and pruned.
pub(super) fn bg_status_socket(path: &Path, pid: u32) -> io::Result<Option<BgStatus>> {
    let mut stream = match connect_socket(path, pid) {
        Ok(stream) => stream,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => return Ok(None),
        Err(e) => return Err(e),
    };
    let deadline = std::time::Instant::now() + QUERY_TIMEOUT;
    stream.set_write_timeout(Some(QUERY_TIMEOUT))?;
    let hello = Frame::Hello(Hello {
        v: frame::VERSION,
        purpose: PURPOSE_BG_STATUS.into(),
        size: Size::default(),
        takeover: false,
        term_env: None,
        ssh_auth_sock: None,
    })
    .encode();
    stream.write_all(&hello)?;
    let mut decoder = Decoder::default();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(frame) = decoder.next()? {
            return match frame {
                Frame::BgStatus(st) => Ok(Some(st)),
                Frame::Refused(r) => {
                    Err(io::Error::other(format!("refused ({}) [worker version {}]", r.reason, r.version)))
                }
                _ => continue,
            };
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "status query timed out"));
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut buf) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed before replying")),
            Ok(n) => decoder.feed(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Ask worker `pid` to stop gracefully over its attach socket without printing status lines.
pub(super) fn stop_socket_quiet(pid: u32, timeout: std::time::Duration) -> bool {
    let Ok(mut stream) = connect(pid) else { return false };
    let deadline = std::time::Instant::now() + timeout;
    let hello = Frame::Hello(Hello {
        v: frame::VERSION,
        purpose: PURPOSE_STOP.into(),
        size: Size::default(),
        takeover: false,
        term_env: None,
        ssh_auth_sock: None,
    })
    .encode();
    if stream.set_write_timeout(Some(timeout)).and_then(|()| stream.write_all(&hello)).is_err() {
        return false;
    }
    let mut decoder = Decoder::default();
    let mut buf = [0u8; 4096];
    loop {
        match decoder.next() {
            Ok(Some(Frame::Exit(_))) => return true,
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(_) => return false,
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            return false;
        }
        match stream.read(&mut buf) {
            Ok(0) => return !still_running(pid),
            Ok(n) => decoder.feed(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// Ask worker `pid` to stop gracefully over its attach socket. Never signals a pid.
pub(super) fn stop_socket(pid: u32, label: &str) -> i32 {
    let mut stream = match connect(pid) {
        Ok(stream) => stream,
        Err(e) => match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                eprintln!("mare: no detachable session with pid {pid}");
                return NOT_FOUND;
            }
            _ => {
                eprintln!("mare: cannot stop session {label} (pid {pid}): {e}");
                return 1;
            }
        },
    };
    let deadline = std::time::Instant::now() + STOP_WAIT;
    let hello = Frame::Hello(Hello {
        v: frame::VERSION,
        purpose: PURPOSE_STOP.into(),
        size: Size::default(),
        takeover: false,
        term_env: None,
        ssh_auth_sock: None,
    })
    .encode();
    if let Err(e) = stream.set_write_timeout(Some(STOP_WAIT)).and_then(|()| stream.write_all(&hello)) {
        eprintln!("mare: cannot stop session {label} (pid {pid}): {e}");
        return 1;
    }
    let mut decoder = Decoder::default();
    let mut buf = [0u8; 4096];
    loop {
        match decoder.next() {
            Ok(Some(Frame::Exit(_))) => {
                eprintln!("Stopped session {label} (pid {pid}).");
                return 0;
            }
            Ok(Some(Frame::Refused(r))) => {
                if r.reason == "version" {
                    eprintln!(
                        "mare: session {pid} runs mare {}, which this mare ({}) cannot stop",
                        r.version,
                        env!("CARGO_PKG_VERSION")
                    );
                } else {
                    eprintln!("mare: session {pid} refused the stop request ({})", r.reason);
                }
                return 1;
            }
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(e) => {
                eprintln!("mare: lost connection while stopping session {label} (pid {pid}): {e}");
                return 1;
            }
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            eprintln!("mare: session {label} (pid {pid}) did not stop within 30s");
            return 1;
        }
        if let Err(e) = stream.set_read_timeout(Some(left)) {
            eprintln!("mare: cannot stop session {label} (pid {pid}): {e}");
            return 1;
        }
        match stream.read(&mut buf) {
            Ok(0) => {
                if still_running(pid) {
                    eprintln!("mare: connection lost while stopping session {label} (pid {pid})");
                } else {
                    eprintln!("mare: session {label} (pid {pid}) ended without reporting an exit status");
                }
                return 1;
            }
            Ok(n) => decoder.feed(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                eprintln!("mare: session {label} (pid {pid}) did not stop within 30s");
                return 1;
            }
            Err(e) => {
                eprintln!("mare: cannot stop session {label} (pid {pid}): {e}");
                return 1;
            }
        }
    }
}

/// Whether the worker is still accepting connections after a brief wait for a dying one to close
/// its listening socket.
pub(super) fn still_running(pid: u32) -> bool {
    let deadline = std::time::Instant::now() + DEATH_WAIT;
    while connect(pid).is_ok() {
        if std::time::Instant::now() >= deadline {
            return true;
        }
        // sleep-ok: waits for a dying worker's listening socket to close
        std::thread::sleep(DEATH_POLL);
    }
    false
}

/// What is typed goes to whoever serves the socket, so it has to be this user's alone.
fn connect_to(path: &Path) -> io::Result<UnixStream> {
    // SAFETY: geteuid has no preconditions.
    check_socket(&std::fs::symlink_metadata(path)?, unsafe { libc::geteuid() })?;
    UnixStream::connect(path)
}

fn check_socket(meta: &std::fs::Metadata, me: u32) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let denied = |why: String| Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    if !meta.file_type().is_socket() {
        return denied("its attach socket is not a socket".into());
    }
    if meta.uid() != me {
        return denied(format!("its attach socket belongs to user {}", meta.uid()));
    }
    if meta.mode() & 0o077 != 0 {
        return denied(format!("other users can open its attach socket (mode {:03o})", meta.mode() & 0o777));
    }
    Ok(())
}

/// Why the relay stopped.
enum End {
    Detached {
        reason: String,
    },
    Exit(i32),
    Refused {
        reason: String,
        version: String,
    },
    /// the connection ended without a word
    Lost,
}

/// Serve this terminal to the worker until it detaches, exits or goes away; returns the exit code.
pub(super) fn run(stream: UnixStream, pid: u32) -> i32 {
    let mut modes = TerminalModes::default();
    let released = Arc::new(AtomicBool::new(false));
    let mut welcome_name: Option<String> = None;
    let end = match start(&stream, &released) {
        Ok(()) => forward_output(&stream, &mut modes, &mut welcome_name),
        Err(e) => {
            tty::leave_raw();
            eprintln!("mare: cannot attach: {e}");
            return 1;
        }
    };
    tty::leave_raw();
    let mut out = io::stdout();
    if !matches!(end, End::Refused { .. }) {
        let _ = out.write_all(&modes.leave_bytes()).and_then(|()| out.flush());
    }
    // the terminal may be gone: a message that can't be written is no error
    let mut err = io::stderr();
    let label = welcome_name.unwrap_or_else(|| pid.to_string());
    let reattach = super::attach_command(&label);
    match end {
        End::Exit(code) => code,
        End::Refused { reason, version } => {
            let _ = match reason.as_str() {
                "attached" => writeln!(err, "mare: session {pid} is already attached to a terminal"),
                "version" => writeln!(
                    err,
                    "mare: session {pid} runs mare {version}, which this mare ({}) cannot attach to",
                    env!("CARGO_PKG_VERSION")
                ),
                _ => writeln!(err, "mare: session {pid} refused the terminal ({reason})"),
            };
            1
        }
        End::Detached { reason } if reason == "taken_over" => {
            let _ = writeln!(err, "Detached: attached from another terminal. Reattach: {reattach}");
            0
        }
        End::Detached { .. } => {
            let _ = writeln!(err, "Detached. Reattach: {reattach}");
            0
        }
        // SIGTERM or SIGHUP asked this process to stop
        End::Lost if released.load(Ordering::SeqCst) => {
            let _ = writeln!(err, "\r\nDetached. Reattach: {reattach}");
            0
        }
        End::Lost => {
            let _ = if still_running(pid) {
                writeln!(err, "\r\nmare: connection lost; the session keeps running. Reattach: {reattach}")
            } else {
                writeln!(err, "\r\nmare: session {pid} ended unexpectedly")
            };
            1
        }
    }
}

/// Raw mode, `hello`, and the threads that send what this terminal types and how it is resized.
fn start(stream: &UnixStream, released: &Arc<AtomicBool>) -> io::Result<()> {
    let size = terminal_size();
    let term_env = Some(mare_shared::term_env::collect());
    let ssh_auth_sock = std::env::var("SSH_AUTH_SOCK").ok().filter(|v| super::agent_link::is_valid_target(v));
    let to_worker = Arc::new(ToWorker { stream: stream.try_clone()?, writing: Mutex::new(()) });
    let signals = watch_signals()?;
    // before `hello`: the session asks the terminal questions at once, and the answers must not
    // be echoed
    tty::enter_raw()?;
    to_worker.send(
        &Frame::Hello(Hello {
            v: frame::VERSION,
            purpose: PURPOSE_ATTACH.into(),
            size,
            takeover: true,
            term_env,
            ssh_auth_sock,
        })
        .encode(),
    )?;

    let input = to_worker.clone();
    spawn("mare-relay-input", move || {
        let mut stdin = io::stdin().lock();
        let mut buf = [0u8; CHUNK];
        loop {
            match stdin.read(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // the terminal is gone
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if input.send(&frame::input(&buf[..n])).is_err() {
                        break;
                    }
                }
            }
        }
        input.close();
    })?;
    let released = released.clone();
    spawn("mare-relay-signals", move || {
        let mut signals = signals;
        let mut signal = [0u8; 1];
        while signals.read_exact(&mut signal).is_ok() {
            if libc::c_int::from(signal[0]) == libc::SIGWINCH {
                let _ = to_worker.send(&Frame::Resize(terminal_size()).encode());
            } else {
                released.store(true, Ordering::SeqCst);
                to_worker.close();
            }
        }
    })
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new().name(name.into()).spawn(run).map(drop)
}

struct ToWorker {
    stream: UnixStream,
    writing: Mutex<()>,
}

impl ToWorker {
    fn send(&self, frame: &[u8]) -> io::Result<()> {
        let _whole_frame = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        (&self.stream).write_all(frame)
    }

    /// End the connection, also under a `send` that waits for a busy session; the thread that
    /// forwards output sees its end.
    fn close(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// The signals that concern the terminal, as one byte each.
fn watch_signals() -> io::Result<UnixStream> {
    let (signals, raised) = UnixStream::pair()?;
    raised.set_nonblocking(true)?;
    for signal in [libc::SIGWINCH, libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        let raised = raised.try_clone()?;
        // SAFETY: the handler only calls write(2), which is async-signal-safe.
        unsafe {
            signal_hook_registry::register(signal, move || {
                let byte = signal as u8;
                libc::write(raised.as_raw_fd(), (&raw const byte).cast(), 1);
            })?;
        }
    }
    Ok(signals)
}

fn forward_output(stream: &UnixStream, modes: &mut TerminalModes, welcome_name: &mut Option<String>) -> End {
    let mut stream = stream;
    let mut frames = Decoder::default();
    let mut buf = [0u8; CHUNK];
    let mut out = io::stdout();
    loop {
        loop {
            match frames.next() {
                Ok(Some(Frame::Output(bytes))) => {
                    modes.feed(&bytes);
                    if out.write_all(&bytes).and_then(|()| out.flush()).is_err() {
                        return End::Lost;
                    }
                }
                Ok(Some(Frame::Welcome(w))) => {
                    *welcome_name = w.name;
                }
                Ok(Some(Frame::Detached(d))) => return End::Detached { reason: d.reason },
                Ok(Some(Frame::Exit(exit))) => return End::Exit(exit.code),
                Ok(Some(Frame::Refused(r))) => return End::Refused { reason: r.reason, version: r.version },
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => return End::Lost,
            }
        }
        match stream.read(&mut buf) {
            Ok(n) if n > 0 => frames.feed(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            _ => return End::Lost,
        }
    }
}

/// The terminal modes the forwarded output left on that can only be undone by knowing them: a
/// blind pop would take the kitty keyboard entry of the shell or multiplexer around this process.
#[derive(Debug, Default)]
struct TerminalModes {
    alt_screen: bool,
    /// kitty keyboard entries pushed on the main and on the alternate screen
    kitty: [usize; 2],
    modify_other_keys: bool,
    /// the control sequence being read, without its `ESC [`
    sequence: Option<Vec<u8>>,
    escape: bool,
}

/// No sequence that matters here is longer.
const MAX_SEQUENCE: usize = 64;

impl TerminalModes {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if std::mem::take(&mut self.escape) && b == b'[' {
                self.sequence = Some(Vec::new());
            } else if b == 0x1b {
                self.escape = true;
                self.sequence = None;
            } else if let Some(sequence) = &mut self.sequence {
                sequence.push(b);
                let ended = (0x40..=0x7e).contains(&b);
                if ended || sequence.len() > MAX_SEQUENCE {
                    let sequence = self.sequence.take().unwrap_or_default();
                    if ended {
                        self.apply(&sequence);
                    }
                }
            }
        }
    }

    fn apply(&mut self, sequence: &[u8]) {
        let kitty = &mut self.kitty[usize::from(self.alt_screen)];
        match sequence {
            [b'?', modes @ .., set @ (b'h' | b'l')] => {
                if modes.split(|b| *b == b';').any(|m| m == b"1049") {
                    self.alt_screen = *set == b'h';
                }
            }
            [b'>', .., b'u'] => *kitty += 1,
            [b'<', count @ .., b'u'] => {
                let count = std::str::from_utf8(count).ok().and_then(|c| c.parse().ok()).unwrap_or(1);
                *kitty = kitty.saturating_sub(count);
            }
            b">4;2m" => self.modify_other_keys = true,
            b">4;0m" => self.modify_other_keys = false,
            _ => {}
        }
    }

    /// What hands the terminal back, as the TUI writes it when it exits.
    fn leave_bytes(&self) -> Vec<u8> {
        let [main, alt] = self.kitty;
        let mut b = Vec::new();
        // the TUI has one entry per screen; a program it started may have left more
        if self.alt_screen {
            b.extend(mare_tui::modes::KITTY_POP.repeat(alt.saturating_sub(1)));
        }
        b.extend(mare_tui::modes::leave_bytes_with(main > 0, alt > 0, self.alt_screen, self.modify_other_keys));
        b.extend(mare_tui::modes::KITTY_POP.repeat(main.saturating_sub(1)));
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_a_private_socket_of_this_user_is_attached() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.sock");
        let _server = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(connect_to(&path).is_ok());

        for mode in [0o660, 0o606] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(connect_to(&path).unwrap_err().kind(), io::ErrorKind::PermissionDenied, "mode {mode:o}");
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        // SAFETY: geteuid has no preconditions.
        let other = unsafe { libc::geteuid() } + 1;
        assert_eq!(check_socket(&meta, other).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn a_lost_session_is_undone_from_what_it_turned_on() {
        let left = |output: &[u8]| {
            let mut modes = TerminalModes::default();
            // byte by byte: a sequence may be split anywhere
            output.iter().for_each(|b| modes.feed(&[*b]));
            String::from_utf8(modes.leave_bytes()).unwrap()
        };
        // nothing pushed: an entry of the shell around the relay stays
        let idle = left(b"\x1b[?2004hhello");
        assert!(!idle.contains("\x1b[<") && !idle.contains("1049") && idle.contains("\x1b[?2004l"), "{idle:?}");
        // an entry on each screen, popped on the screen it belongs to
        let both = left(b"\x1b[>5u\x1b[?1049h\x1b[>5uframe");
        let leave_alt = both.find("\x1b[?1049l").expect("leaves the alternate screen");
        assert_eq!(both[..leave_alt].matches("\x1b[<1u").count(), 1, "{both:?}");
        assert_eq!(both[leave_alt..].matches("\x1b[<1u").count(), 1, "{both:?}");
        // the session already left the terminal: nothing is popped twice
        let done = left(b"\x1b[>5u\x1b[?1049h\x1b[>5uframe\x1b[<1u\x1b[?1049l\x1b[<1u");
        assert!(!done.contains("\x1b[<") && !done.contains("1049"), "{done:?}");
    }
}
