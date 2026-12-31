//! The worker side: the process that runs the session owns the pseudo-terminal the TUI draws on
//! and serves it to one relay at a time.
//!
//! The server runs on its own OS thread and never calls Lua, so an attach is answered while the
//! Lua VM is busy. With a relay connected, output is forwarded at the relay's pace; without one it
//! is read and dropped, so the TUI never blocks on a full terminal.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mare_binding::platform::self_pty::{self, Ready, wait_ready};
use mare_host::Host;
use serde_json::Value as J;

use super::TerminalEvent;
use super::agent_link::AgentLink;
use super::connection::{Connection, is_retry, peer_uid};
use super::frame::{
    self, BgStatus, Detached, Exit, Frame, Hello, Info, PURPOSE_ATTACH, PURPOSE_BG_STATUS, PURPOSE_QUERY, PURPOSE_STOP,
    Refused, Welcome,
};
use super::launch::WorkerSpec;

/// How long a foreground worker waits for the relay that started it.
const FIRST_ATTACH_WAIT: Duration = Duration::from_secs(10);
/// How long the last output and the `detached` frame may take to reach the relay.
const DETACH_FLUSH: Duration = Duration::from_secs(1);
/// Terminal output still unread when the terminal is let go is forwarded up to this size: a
/// background command may keep writing.
const LAST_OUTPUT_MAX: usize = frame::MAX_PAYLOAD;
/// Screen output buffered for a `--bg` worker until its first attach, written to
/// `<log>/bg-<pid>.out` if the worker ends without ever being attached.
const PRE_ATTACH_MAX: usize = frame::MAX_PAYLOAD;
/// Maximum number of `bg-<pid>.out` files kept in `<log>` (the log dir has no general rule for
/// auxiliary files; `mare.log` rotates separately).
const BG_OUT_KEEP: usize = 10;
const TRUNCATED_NOTICE: &[u8] = b"[mare: earlier output truncated]\n";
const CHUNK: usize = 16 * 1024;

pub(super) fn bg_out_path_in(log_dir: &Path, pid: u32) -> PathBuf {
    log_dir.join(format!("bg-{pid}.out"))
}

fn is_bg_out_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("bg-"))
        .and_then(|n| n.strip_suffix(".out"))
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

fn prune_bg_out_in(log_dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(log_dir) else { return };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !is_bg_out_file(&path) || !entry.file_type().is_ok_and(|t| t.is_file()) {
                return None;
            }
            let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, path) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(path);
    }
}

#[derive(Default)]
struct PreAttachBuffer {
    bytes: std::collections::VecDeque<u8>,
    truncated: bool,
}

impl PreAttachBuffer {
    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= PRE_ATTACH_MAX {
            self.bytes.clear();
            self.bytes.extend(&data[data.len() - PRE_ATTACH_MAX..]);
            self.truncated = true;
        } else {
            let total = self.bytes.len() + data.len();
            if total > PRE_ATTACH_MAX {
                self.bytes.drain(..total - PRE_ATTACH_MAX);
                self.truncated = true;
            }
            self.bytes.extend(data);
        }
    }

    fn finish_bytes(&self) -> Vec<u8> {
        let (front, back) = self.bytes.as_slices();
        if !self.truncated {
            let mut out = Vec::with_capacity(self.bytes.len());
            out.extend_from_slice(front);
            out.extend_from_slice(back);
            return out;
        }
        let tail_max = PRE_ATTACH_MAX.saturating_sub(TRUNCATED_NOTICE.len());
        let skip = self.bytes.len().saturating_sub(tail_max);
        let mut out = Vec::with_capacity(TRUNCATED_NOTICE.len() + (self.bytes.len() - skip));
        out.extend_from_slice(TRUNCATED_NOTICE);
        if skip < front.len() {
            out.extend_from_slice(&front[skip..]);
            out.extend_from_slice(back);
        } else {
            out.extend_from_slice(&back[skip - front.len()..]);
        }
        out
    }

    fn write_log(&self, log_dir: &Path, pid: u32) -> Option<PathBuf> {
        if self.bytes.is_empty() {
            return None;
        }
        let path = bg_out_path_in(log_dir, pid);
        let content = self.finish_bytes();
        if mare_shared::private::create_dir_all(log_dir).is_err()
            || mare_shared::paths::write_atomic(&path, &content, mare_shared::paths::WriteMode::Private).is_err()
        {
            return None;
        }
        prune_bg_out_in(log_dir, BG_OUT_KEEP);
        Some(path)
    }
}

type Notify = Box<dyn Fn(TerminalEvent) + Send>;

enum Request {
    /// Tell the TUI about attaches and detaches from now on.
    Watch(Notify),
    /// Mirror relay attachment onto the host UI handle (`mare.ui.detach_terminal`).
    BindUi(Arc<mare_shared::ui::UiShared>),
    /// Let the relay go; the session keeps running.
    Detach,
    /// The process is about to exit with `code`.
    Finish { code: i32, within: Duration, done: Sender<()> },
}

/// Snapshot served to `query` and `bg_status` on the attach thread without touching Lua.
struct AttachInfo {
    name: Option<String>,
    cwd: String,
    session_id: Option<String>,
    title: Option<String>,
    status: String,
    started_at_ms: u64,
    background: bool,
    ever_attached: bool,
    startup_ready: bool,
    prompt_started: bool,
    startup_error: Option<String>,
}

fn event_error_text(payload: &J) -> Option<String> {
    let err = payload.get("error")?;
    err.as_str()
        .map(str::to_string)
        .or_else(|| err.get("message").and_then(J::as_str).map(str::to_string))
        .filter(|s| !s.is_empty())
}

impl AttachInfo {
    fn to_frame(&self, attached: bool) -> Info {
        Info {
            name: self.name.clone(),
            pid: std::process::id(),
            cwd: self.cwd.clone(),
            session_id: self.session_id.clone(),
            title: self.title.clone(),
            status: self.status.clone(),
            attached,
            started_at_ms: self.started_at_ms,
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    fn to_bg_status(&self) -> BgStatus {
        BgStatus {
            name: self.name.clone(),
            pid: std::process::id(),
            startup_ready: self.startup_ready,
            prompt_started: self.prompt_started,
            startup_error: self.startup_error.clone(),
        }
    }

    fn apply_status(&mut self, value: &J) {
        if let Some(state) = value.get("state").and_then(J::as_str).filter(|s| !s.is_empty()) {
            self.status = state.to_string();
        }
        if let Some(sid) = value.pointer("/session/session_id").and_then(J::as_str).filter(|s| !s.is_empty()) {
            self.session_id = Some(sid.to_string());
        }
    }

    fn apply_event(&mut self, name: &str, payload: &J) {
        match name {
            "status/changed" => self.apply_status(payload),
            "session/started" => {
                if let Some(sid) = payload.get("session_id").and_then(J::as_str).filter(|s| !s.is_empty()) {
                    self.session_id = Some(sid.to_string());
                }
            }
            "session/new" => {
                if let Some(sid) = payload.get("session_id").and_then(J::as_str).filter(|s| !s.is_empty()) {
                    self.session_id = Some(sid.to_string());
                }
                self.title = None;
            }
            "session/loaded" => {
                if let Some(sid) = payload.get("session_id").and_then(J::as_str).filter(|s| !s.is_empty()) {
                    self.session_id = Some(sid.to_string());
                }
                if let Some(title) = payload.get("name").and_then(J::as_str) {
                    self.title = (!title.is_empty()).then(|| title.to_string());
                }
            }
            "session/named" => {
                let title = payload.get("name").and_then(J::as_str).filter(|s| !s.is_empty()).map(str::to_string);
                self.title = title;
            }
            "step/started" => {
                self.prompt_started = true;
            }
            "turn/completed" => {
                let not_sent = payload.get("not_sent").and_then(J::as_bool) == Some(true);
                if not_sent {
                    if self.background && !self.ever_attached && !self.prompt_started && self.startup_error.is_none() {
                        self.startup_error =
                            Some(event_error_text(payload).unwrap_or_else(|| "prompt was not sent".into()));
                    }
                } else {
                    self.prompt_started = true;
                }
            }
            _ => {}
        }
    }
}

struct Handle {
    requests: Mutex<Sender<Request>>,
    wake: UnixStream,
    info: Arc<Mutex<AttachInfo>>,
    attached: Arc<AtomicBool>,
    attached_tx: tokio::sync::watch::Sender<bool>,
    background: bool,
}

static WORKER: OnceLock<Handle> = OnceLock::new();

pub(crate) fn is_worker() -> bool {
    WORKER.get().is_some()
}

pub(crate) fn is_background() -> bool {
    WORKER.get().is_some_and(|w| w.background)
}

pub(crate) fn is_attached() -> bool {
    WORKER.get().is_some_and(|w| w.attached.load(Ordering::Acquire))
}

pub(crate) fn subscribe_attached() -> Option<tokio::sync::watch::Receiver<bool>> {
    WORKER.get().map(|w| w.attached_tx.subscribe())
}

pub(crate) fn mark_startup_ready() {
    if let Some(worker) = WORKER.get() {
        worker.info.lock().unwrap_or_else(|e| e.into_inner()).startup_ready = true;
    }
}

/// Record a fatal startup error on an unattached `--bg` worker so its launcher exits 1 with the
/// reason and stops the worker. Returns `true` when recorded.
pub(crate) fn fail_background_startup(error: &str) -> bool {
    let Some(worker) = WORKER.get() else { return false };
    if !worker.background {
        return false;
    }
    let mut info = worker.info.lock().unwrap_or_else(|e| e.into_inner());
    if info.ever_attached {
        return false;
    }
    if info.startup_error.is_none() {
        info.startup_error = Some(error.to_string());
    }
    true
}

/// Record the real working directory (after `-C`) and choose an initial session name before
/// `init.lua` and plugins run. Returns the session name.
pub(crate) fn init_session(cwd: &Path, configured_name: Option<&str>) -> Option<String> {
    let worker = WORKER.get()?;
    let mut info = worker.info.lock().unwrap_or_else(|e| e.into_inner());
    info.cwd = cwd.to_string_lossy().into_owned();
    if let Some(name) = configured_name.filter(|s| !s.is_empty()) {
        info.name = Some(name.to_string());
    } else if info.name.is_none() {
        info.name = Some(crate::peer::default_name_for(cwd));
    }
    info.name.clone()
}

pub(crate) fn name() -> Option<String> {
    WORKER.get()?.info.lock().unwrap_or_else(|e| e.into_inner()).name.clone()
}

pub(crate) fn set_name(name: &str) {
    if let Some(worker) = WORKER.get() {
        worker.info.lock().unwrap_or_else(|e| e.into_inner()).name = Some(name.to_string());
    }
}

/// Keep the worker's `query` snapshot up to date from the host's event log on the local set
/// (never on the attach thread).
pub(crate) fn observe_host(host: &Arc<Host>) {
    let Some(worker) = WORKER.get() else { return };
    let info = worker.info.clone();
    let initial_status = crate::peer::current_status(host);
    {
        let mut snap = info.lock().unwrap_or_else(|e| e.into_inner());
        snap.cwd = host.cwd.to_string_lossy().into_owned();
        if snap.name.is_none() {
            snap.name =
                Some(crate::peer::configured_name(host).unwrap_or_else(|| crate::peer::default_name_for(&host.cwd)));
        }
        snap.status = "idle".into();
        snap.apply_status(&initial_status);
        *host.ui.detach_name.write().unwrap() = snap.name.clone();
    }
    host.ui.detach_attached.store(worker.attached.load(Ordering::Acquire), Ordering::Release);
    send(Request::BindUi(host.ui.clone()));
    let mut cursor = host.kernel.open_cursor(Arc::new(|e| {
        matches!(
            e,
            "status/changed"
                | "session/started"
                | "session/new"
                | "session/loaded"
                | "session/named"
                | "step/started"
                | "turn/completed"
        )
        .then_some(true)
    }));
    let tracked = host.clone();
    tokio::task::spawn_local(async move {
        while let Some(rec) = cursor.recv().await {
            match rec {
                mare_kernel::CursorRecord::Event { event, selected } if selected => {
                    info.lock().unwrap_or_else(|e| e.into_inner()).apply_event(&event.name, &event.payload);
                }
                mare_kernel::CursorRecord::Lagged { .. } | mare_kernel::CursorRecord::Dropped { .. } => {
                    let status = crate::peer::current_status(&tracked);
                    info.lock().unwrap_or_else(|e| e.into_inner()).apply_status(&status);
                }
                mare_kernel::CursorRecord::Event { .. } => {}
            }
        }
    });
}

fn send(request: Request) {
    let Some(worker) = WORKER.get() else { return };
    let sent = worker.requests.lock().unwrap_or_else(|e| e.into_inner()).send(request);
    if sent.is_ok() {
        // a full wake pipe already wakes the server
        let _ = (&worker.wake).write(&[1]);
    }
}

/// Report attaches and detaches to the TUI, starting with one it missed while it started.
pub(crate) fn watch(notify: impl Fn(TerminalEvent) + Send + 'static) {
    send(Request::Watch(Box::new(notify)));
}

/// Release the terminal; the session keeps running.
pub(crate) fn detach() {
    send(Request::Detach);
}

/// Forward what the TUI wrote last, tell the relay the exit code and remove the socket. The
/// process must exit right after.
pub(crate) fn finish(code: i32, within: Duration) {
    if !is_worker() {
        return;
    }
    let (done, finished) = channel();
    send(Request::Finish { code, within, done });
    let _ = finished.recv_timeout(within + Duration::from_millis(100));
}

/// Become the worker of a detachable session. Runs before any other thread exists: it changes the
/// environment and the standard streams.
pub(super) fn start(spec: &WorkerSpec) -> anyhow::Result<()> {
    let pid = std::process::id();
    // SAFETY: still single-threaded (called first thing in `main`)
    unsafe {
        std::env::remove_var(super::WORKER_ENV);
        std::env::set_var(super::SELF_ENV, pid.to_string());
    }
    // bound before the terminal is adopted: until then an error still reaches the launcher
    let path = super::socket_path(pid);
    mare_binding::peers::ensure_private_dir(&mare_shared::paths::attach_dir())?;
    let listener = mare_binding::platform::bind_unix(&path, 0o600)?;
    let socket = SocketFile(path);
    listener.set_nonblocking(true)?;
    let initial_ssh_auth_sock = std::env::var("SSH_AUTH_SOCK").ok();
    let agent_link = match AgentLink::open(mare_shared::paths::agent_dir(), pid) {
        Ok(mut link) => {
            if spec.background
                && let Err(e) = link.sync(initial_ssh_auth_sock.as_deref())
            {
                eprintln!("mare: warning: could not initialize SSH agent link: {e}");
            }
            // SAFETY: still single-threaded (called first thing in `main`)
            unsafe { std::env::set_var("SSH_AUTH_SOCK", link.path()) };
            Some(link)
        }
        Err(e) => {
            eprintln!("mare: warning: SSH agent link disabled: {e}");
            None
        }
    };
    let (wake, woken) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    woken.set_nonblocking(true)?;
    let (requests, received) = channel();
    let (first_tx, first_rx) = if spec.background {
        (None, None)
    } else {
        let (tx, rx) = channel();
        (Some(tx), Some(rx))
    };

    let master = self_pty::adopt(spec.size.into())?;
    set_nonblocking(&master)?;
    let info = Arc::new(Mutex::new(AttachInfo {
        name: None,
        cwd: std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        session_id: None,
        title: None,
        status: "starting".into(),
        started_at_ms: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0),
        background: spec.background,
        ever_attached: false,
        startup_ready: false,
        prompt_started: false,
        startup_error: None,
    }));
    let attached = Arc::new(AtomicBool::new(false));
    let (attached_tx, _) = tokio::sync::watch::channel(false);
    let server = Server {
        listener,
        socket,
        agent_link,
        woken,
        requests: received,
        master,
        master_open: true,
        joining: Vec::new(),
        relay: None,
        attached: attached.clone(),
        attached_tx: attached_tx.clone(),
        ui: None,
        stoppers: Vec::new(),
        stopping: false,
        to_master: Vec::new(),
        reattached: false,
        first_attach: first_tx,
        pre_attach: spec.background.then(PreAttachBuffer::default),
        notify: None,
        info: info.clone(),
    };
    std::thread::Builder::new().name("mare-attach".into()).spawn(move || server.run())?;
    let _ = WORKER.set(Handle {
        requests: Mutex::new(requests),
        wake,
        info,
        attached,
        attached_tx,
        background: spec.background,
    });

    // A foreground launch starts its TUI once the real terminal is behind the pseudo-terminal:
    // the capability probe is then answered within its time limit, and startup messages have a
    // reader. A `--bg` worker starts detached.
    if let Some(first_attach) = first_rx
        && first_attach.recv_timeout(FIRST_ATTACH_WAIT).is_err()
    {
        finish(1, Duration::ZERO);
        mare_binding::platform::exit(1);
    }
    Ok(())
}

/// Removes the socket file: while one exists, sandboxed commands of every mare process need the
/// host-protected directories hidden.
struct SocketFile(PathBuf);

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn set_nonblocking(file: &File) -> io::Result<()> {
    // SAFETY: fcntl on an open descriptor this process alone uses.
    unsafe {
        let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
        if flags == -1 || libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

struct Server {
    listener: UnixListener,
    socket: SocketFile,
    agent_link: Option<AgentLink>,
    woken: UnixStream,
    requests: Receiver<Request>,
    master: File,
    master_open: bool,
    joining: Vec<Connection>,
    relay: Option<Connection>,
    attached: Arc<AtomicBool>,
    attached_tx: tokio::sync::watch::Sender<bool>,
    ui: Option<Arc<mare_shared::ui::UiShared>>,
    /// `mare bg stop` callers waiting for `exit{code}` when shutdown completes
    stoppers: Vec<Connection>,
    /// a `stop` request already raised SIGTERM; a second one would force-exit
    stopping: bool,
    /// input the TUI has not read yet
    to_master: Vec<u8>,
    /// a relay came after the one the worker started with
    reattached: bool,
    /// releases the startup, which waits for the first relay
    first_attach: Option<Sender<()>>,
    /// `--bg` output kept until the first attach; written to `<log>/bg-<pid>.out` on unattached
    /// exit
    pre_attach: Option<PreAttachBuffer>,
    notify: Option<Notify>,
    info: Arc<Mutex<AttachInfo>>,
}

impl Server {
    fn run(mut self) {
        loop {
            let want = |fd: RawFd, read: bool, write: bool| Ready { fd, read, write };
            let relay = self.relay.as_ref().map(|r| (r.stream.as_raw_fd(), r.out.is_empty()));
            // the relay sets the pace: terminal output is read once the last of it was sent on
            let read_master = self.master_open && relay.is_none_or(|(_, sent)| sent);
            let mut fds = vec![
                want(self.woken.as_raw_fd(), true, false),
                want(self.listener.as_raw_fd(), true, false),
                want(self.master.as_raw_fd(), read_master, self.master_open && !self.to_master.is_empty()),
                relay.map_or(want(-1, false, false), |(fd, sent)| want(fd, self.to_master.is_empty(), !sent)),
            ];
            fds.extend(self.joining.iter().map(|c| want(c.stream.as_raw_fd(), true, false)));
            if let Err(e) = wait_ready(&mut fds, None) {
                tracing::error!("attach server stopped: {e}");
                return;
            }
            let (woken, incoming, master, relay) = (fds[0], fds[1], fds[2], fds[3]);
            if master.write {
                self.write_master();
            }
            if master.read {
                self.read_master();
            }
            if relay.write && !self.relay.as_mut().is_none_or(Connection::write) {
                self.relay_gone();
            }
            if relay.read && !self.read_relay() {
                self.relay_gone();
            }
            // newest first: removing one keeps the others' places
            for (i, ready) in fds[4..].iter().enumerate().rev() {
                if ready.read {
                    self.greet(i);
                }
            }
            if incoming.read {
                self.accept();
            }
            if woken.read
                && let Some(done) = self.serve_requests()
            {
                let Self { master, socket, agent_link, .. } = self;
                drop(socket);
                drop(agent_link);
                // closing the master would hang up this session while it still exits
                std::mem::forget(master);
                let _ = done.send(());
                return;
            }
        }
    }

    fn accept(&mut self) {
        let Ok((stream, _)) = self.listener.accept() else { return };
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        let admitted = peer_uid(&stream).is_ok_and(|uid| crate::peer::admit_uid(uid, me, None).is_some());
        if admitted && let Ok(connection) = Connection::new(stream) {
            self.joining.push(connection);
        }
    }

    /// Read from a connection that has not said `hello` yet.
    fn greet(&mut self, index: usize) {
        let connection = &mut self.joining[index];
        let open = connection.read();
        match connection.frames.next() {
            Ok(Some(Frame::Hello(hello))) => {
                let connection = self.joining.remove(index);
                self.hello(connection, &hello);
            }
            Ok(None) if open => {}
            _ => drop(self.joining.remove(index)),
        }
    }

    fn hello(&mut self, mut connection: Connection, hello: &Hello) {
        let version: String = env!("CARGO_PKG_VERSION").into();
        if hello.v != frame::VERSION {
            connection.out = Frame::Refused(Refused { reason: "version".into(), version }).encode();
            connection.flush(DETACH_FLUSH);
            return;
        }
        match hello.purpose.as_str() {
            PURPOSE_QUERY => {
                let info = self.info.lock().unwrap_or_else(|e| e.into_inner()).to_frame(self.relay.is_some());
                connection.out = Frame::Info(info).encode();
                connection.flush(DETACH_FLUSH);
                return;
            }
            PURPOSE_BG_STATUS => {
                let status = self.info.lock().unwrap_or_else(|e| e.into_inner()).to_bg_status();
                connection.out = Frame::BgStatus(status).encode();
                connection.flush(DETACH_FLUSH);
                return;
            }
            PURPOSE_STOP => {
                self.stoppers.push(connection);
                if !self.stopping {
                    self.stopping = true;
                    // SAFETY: raise(SIGTERM) runs the worker's own graceful shutdown path.
                    unsafe { libc::raise(libc::SIGTERM) };
                }
                return;
            }
            PURPOSE_ATTACH => {}
            _ => {
                connection.out = Frame::Refused(Refused { reason: "version".into(), version }).encode();
                connection.flush(DETACH_FLUSH);
                return;
            }
        }
        if self.relay.is_some() {
            if !hello.takeover {
                connection.out = Frame::Refused(Refused { reason: "attached".into(), version }).encode();
                connection.flush(DETACH_FLUSH);
                return;
            }
            // Takeover replaces the old relay directly without a Detached -> Attached flicker.
            self.forward_last_output();
            if let Some(mut old) = self.relay.take() {
                old.out.extend(Frame::Detached(Detached { reason: "taken_over".into() }).encode());
                old.flush(DETACH_FLUSH);
            }
        }
        // First attach discards the pre-attach buffer: `<log>/bg-<pid>.out` is only written when
        // a background worker exits before anyone ever attached.
        self.pre_attach = None;
        self.info.lock().unwrap_or_else(|e| e.into_inner()).ever_attached = true;
        // Apply the attaching client's terminal-identity overlay and SSH agent symlink before
        // sending `Welcome` or waking startup / the App. Older relays omit `term_env` (`None`)
        // and leave both unchanged.
        if let Some(env) = &hello.term_env {
            mare_shared::term_env::set(env);
            if let Some(agent_link) = self.agent_link.as_mut()
                && let Err(e) = agent_link.sync(hello.ssh_auth_sock.as_deref())
            {
                tracing::warn!("could not update SSH agent link: {e}");
            }
        }
        // what the TUI drew for nobody is not for this terminal
        let mut dropped = 0;
        while dropped < LAST_OUTPUT_MAX
            && let Some(bytes) = self.take_output()
        {
            dropped += bytes.len();
        }
        let _ = self_pty::resize(&self.master, hello.size.into());
        let (name, session_id) = {
            let info = self.info.lock().unwrap_or_else(|e| e.into_inner());
            (info.name.clone(), info.session_id.clone())
        };
        connection.out =
            Frame::Welcome(Welcome { v: frame::VERSION, name, pid: std::process::id(), session_id, version }).encode();
        self.relay = Some(connection);
        self.set_attached(true);
        if let Some(first) = self.first_attach.take() {
            let _ = first.send(());
        } else {
            self.reattached = true;
            if self.notify.is_none() || mare_tui::modes::handed_off() {
                // The TUI does not own the terminal (it is still starting, or `$EDITOR` runs):
                // only the program on it can draw it, also when the size stayed the same.
                let _ = self_pty::request_redraw(&self.master);
            }
            self.tell(TerminalEvent::Attached);
        }
        // what the relay sent together with its hello
        if !self.relay_frames() {
            self.relay_gone();
        }
    }

    fn set_attached(&self, attached: bool) {
        self.attached.store(attached, Ordering::Release);
        self.attached_tx.send_if_modified(|cur| {
            if *cur == attached {
                return false;
            }
            *cur = attached;
            true
        });
        if let Some(ui) = &self.ui {
            ui.detach_attached.store(attached, Ordering::Release);
        }
    }

    fn tell(&self, event: TerminalEvent) {
        if let Some(notify) = &self.notify {
            notify(event);
        }
    }

    fn relay_gone(&mut self) {
        if self.relay.take().is_some() {
            self.set_attached(false);
            self.tell(TerminalEvent::Detached);
        }
    }

    fn read_relay(&mut self) -> bool {
        let open = self.relay.as_mut().is_none_or(Connection::read);
        self.relay_frames() && open
    }

    /// Handle the frames that arrived. `false`: this connection can't be used any more.
    fn relay_frames(&mut self) -> bool {
        while let Some(relay) = self.relay.as_mut() {
            match relay.frames.next() {
                Ok(Some(Frame::Input(bytes))) => self.to_master.extend(bytes),
                Ok(Some(Frame::Resize(size))) => {
                    let _ = self_pty::resize(&self.master, size.into());
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("attach connection closed: {e}");
                    return false;
                }
            }
        }
        true
    }

    fn write_master(&mut self) {
        match self.master.write(&self.to_master) {
            Ok(n) => drop(self.to_master.drain(..n)),
            Err(e) => self.master_open = is_retry(&e),
        }
    }

    /// Terminal output that is there now.
    fn take_output(&mut self) -> Option<Vec<u8>> {
        let mut buf = [0u8; CHUNK];
        match self.master.read(&mut buf) {
            Ok(n) if n > 0 => Some(buf[..n].to_vec()),
            Ok(_) => None,
            Err(e) => {
                self.master_open = is_retry(&e);
                None
            }
        }
    }

    fn read_master(&mut self) {
        if let Some(bytes) = self.take_output() {
            if let Some(relay) = self.relay.as_mut() {
                relay.out.extend(frame::output(&bytes));
            } else if let Some(buf) = self.pre_attach.as_mut() {
                buf.push(&bytes);
            }
        }
    }

    /// Forward any terminal output already written into the current relay's buffer (or into the
    /// pre-attach buffer when a `--bg` worker has never been attached).
    fn forward_last_output(&mut self) {
        let mut forwarded = 0;
        while forwarded < LAST_OUTPUT_MAX
            && let Some(bytes) = self.take_output()
        {
            forwarded += bytes.len();
            if let Some(relay) = self.relay.as_mut() {
                relay.out.extend(frame::output(&bytes));
            } else if let Some(buf) = self.pre_attach.as_mut() {
                buf.push(&bytes);
            }
        }
    }

    /// Forward the output already written to the terminal, then `last`.
    fn close_relay(&mut self, last: &Frame, within: Duration) {
        self.forward_last_output();
        if let Some(relay) = self.relay.as_mut() {
            relay.out.extend(last.encode());
            relay.flush(within);
        }
        self.relay_gone();
    }

    fn close_stoppers(&mut self, last: &Frame, within: Duration) {
        let encoded = last.encode();
        for mut stopper in self.stoppers.drain(..) {
            stopper.out.extend_from_slice(&encoded);
            stopper.flush(within);
        }
    }

    /// `Some`: the process is exiting; report there once the socket is gone.
    fn serve_requests(&mut self) -> Option<Sender<()>> {
        let mut scratch = [0u8; 64];
        while self.woken.read(&mut scratch).is_ok_and(|n| n > 0) {}
        while let Ok(request) = self.requests.try_recv() {
            match request {
                Request::Watch(notify) => {
                    self.notify = Some(notify);
                    if self.relay.is_none() {
                        self.tell(TerminalEvent::Detached);
                    } else if self.reattached {
                        self.tell(TerminalEvent::Attached);
                    }
                }
                Request::BindUi(ui) => {
                    ui.detach_attached.store(self.relay.is_some(), Ordering::Release);
                    self.ui = Some(ui);
                }
                Request::Detach => {
                    self.close_relay(&Frame::Detached(Detached { reason: "requested".into() }), DETACH_FLUSH);
                }
                Request::Finish { code, within, done } => {
                    let exit = Frame::Exit(Exit { code });
                    self.close_relay(&exit, within);
                    self.close_stoppers(&exit, within);
                    if let Some(buf) = self.pre_attach.take() {
                        buf.write_log(&mare_shared::paths::log_dir(), std::process::id());
                    }
                    return Some(done);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn pre_attach_buffer_keeps_bounded_tail_and_writes_private_log() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("log");
        let empty = PreAttachBuffer::default();
        assert_eq!(empty.write_log(&log_dir, 1), None);
        assert!(!log_dir.exists());

        let mut buf = PreAttachBuffer::default();
        buf.push(&vec![b'a'; PRE_ATTACH_MAX]);
        buf.push(b"TAIL_ERROR\n");
        let path = buf.write_log(&log_dir, 42).expect("non-empty buffer writes log");
        assert_eq!(path, log_dir.join("bg-42.out"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(&log_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let data = std::fs::read(&path).unwrap();
        assert!(data.len() <= PRE_ATTACH_MAX, "len={}", data.len());
        assert!(data.starts_with(TRUNCATED_NOTICE));
        assert!(data.ends_with(b"TAIL_ERROR\n"));

        // Verify wrapped VecDeque slices (skip inside front vs skip past front into back).
        let mut wrapped = PreAttachBuffer::default();
        wrapped.push(&vec![b'x'; PRE_ATTACH_MAX / 2]);
        wrapped.push(&vec![b'y'; PRE_ATTACH_MAX / 2]);
        wrapped.push(b"WRAPPED_END");
        let wdata = wrapped.finish_bytes();
        assert!(wdata.len() <= PRE_ATTACH_MAX, "len={}", wdata.len());
        assert!(wdata.starts_with(TRUNCATED_NOTICE));
        assert!(wdata.ends_with(b"WRAPPED_END"));
        assert!(wdata[TRUNCATED_NOTICE.len()..].starts_with(b"x"));
    }

    #[test]
    fn prune_bg_out_keeps_newest_and_leaves_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("mare.log");
        let non_pid = dir.path().join("bg-note.out");
        std::fs::write(&other, b"keep").unwrap();
        std::fs::write(&non_pid, b"keep").unwrap();
        for pid in 1..=(BG_OUT_KEEP as u32 + 3) {
            let p = bg_out_path_in(dir.path(), pid);
            std::fs::write(&p, format!("out-{pid}")).unwrap();
            let t = UNIX_EPOCH + Duration::from_secs(pid as u64);
            std::fs::File::open(&p).unwrap().set_modified(t).unwrap();
        }
        prune_bg_out_in(dir.path(), BG_OUT_KEEP);
        assert!(other.exists());
        assert!(non_pid.exists());
        for pid in 1..=3u32 {
            assert!(!bg_out_path_in(dir.path(), pid).exists(), "old bg-{pid}.out must be pruned");
        }
        for pid in 4..=(BG_OUT_KEEP as u32 + 3) {
            assert!(bg_out_path_in(dir.path(), pid).exists(), "recent bg-{pid}.out must be kept");
        }
    }
}
