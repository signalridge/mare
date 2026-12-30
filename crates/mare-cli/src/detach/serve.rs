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
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use mare_binding::platform::self_pty::{self, Ready, wait_ready};

use super::TerminalEvent;
use super::connection::{Connection, is_retry, peer_uid};
use super::frame::{self, Detached, Exit, Frame, Hello, PURPOSE_ATTACH, Refused, Welcome};
use super::launch::WorkerSpec;

/// How long a foreground worker waits for the relay that started it.
const FIRST_ATTACH_WAIT: Duration = Duration::from_secs(10);
/// How long the last output and the `detached` frame may take to reach the relay.
const DETACH_FLUSH: Duration = Duration::from_secs(1);
/// Terminal output still unread when the terminal is let go is forwarded up to this size: a
/// background command may keep writing.
const LAST_OUTPUT_MAX: usize = frame::MAX_PAYLOAD;
const CHUNK: usize = 16 * 1024;

type Notify = Box<dyn Fn(TerminalEvent) + Send>;

enum Request {
    /// Tell the TUI about attaches and detaches from now on.
    Watch(Notify),
    /// Let the relay go; the session keeps running.
    Detach,
    /// The process is about to exit with `code`.
    Finish { code: i32, within: Duration, done: Sender<()> },
}

struct Handle {
    requests: Mutex<Sender<Request>>,
    wake: UnixStream,
}

static WORKER: OnceLock<Handle> = OnceLock::new();

pub(crate) fn is_worker() -> bool {
    WORKER.get().is_some()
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
    let (wake, woken) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    woken.set_nonblocking(true)?;
    let (requests, received) = channel();
    let (attached, first_attach) = channel();

    let master = self_pty::adopt(spec.size.into())?;
    set_nonblocking(&master)?;
    let server = Server {
        listener,
        socket,
        woken,
        requests: received,
        master,
        master_open: true,
        joining: Vec::new(),
        relay: None,
        to_master: Vec::new(),
        reattached: false,
        first_attach: Some(attached),
        notify: None,
    };
    std::thread::Builder::new().name("mare-attach".into()).spawn(move || server.run())?;
    let _ = WORKER.set(Handle { requests: Mutex::new(requests), wake });

    // The TUI starts once the real terminal is behind the pseudo-terminal: the capability probe
    // is then answered within its time limit, and startup messages have a reader.
    if first_attach.recv_timeout(FIRST_ATTACH_WAIT).is_err() {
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
    woken: UnixStream,
    requests: Receiver<Request>,
    master: File,
    master_open: bool,
    joining: Vec<Connection>,
    relay: Option<Connection>,
    /// input the TUI has not read yet
    to_master: Vec<u8>,
    /// a relay came after the one the worker started with
    reattached: bool,
    /// releases the startup, which waits for the first relay
    first_attach: Option<Sender<()>>,
    notify: Option<Notify>,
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
                let Self { master, socket, .. } = self;
                drop(socket);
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
        let refusal = if hello.v != frame::VERSION || hello.purpose != PURPOSE_ATTACH {
            Some("version")
        } else if self.relay.is_some() {
            Some("attached")
        } else {
            None
        };
        if let Some(reason) = refusal {
            let version = env!("CARGO_PKG_VERSION").into();
            connection.out = Frame::Refused(Refused { reason: reason.into(), version }).encode();
            connection.flush(DETACH_FLUSH);
            return;
        }
        // what the TUI drew for nobody is not for this terminal
        let mut dropped = 0;
        while dropped < LAST_OUTPUT_MAX
            && let Some(bytes) = self.take_output()
        {
            dropped += bytes.len();
        }
        let _ = self_pty::resize(&self.master, hello.size.into());
        connection.out = Frame::Welcome(Welcome {
            v: frame::VERSION,
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").into(),
        })
        .encode();
        self.relay = Some(connection);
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

    fn tell(&self, event: TerminalEvent) {
        if let Some(notify) = &self.notify {
            notify(event);
        }
    }

    fn relay_gone(&mut self) {
        if self.relay.take().is_some() {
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
        if let Some(bytes) = self.take_output()
            && let Some(relay) = self.relay.as_mut()
        {
            relay.out.extend(frame::output(&bytes));
        }
    }

    /// Forward the output already written to the terminal, then `last`.
    fn close_relay(&mut self, last: &Frame, within: Duration) {
        let mut forwarded = 0;
        while forwarded < LAST_OUTPUT_MAX
            && let Some(bytes) = self.take_output()
        {
            forwarded += bytes.len();
            if let Some(relay) = self.relay.as_mut() {
                relay.out.extend(frame::output(&bytes));
            }
        }
        if let Some(relay) = self.relay.as_mut() {
            relay.out.extend(last.encode());
            relay.flush(within);
        }
        self.relay_gone();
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
                Request::Detach => {
                    self.close_relay(&Frame::Detached(Detached { reason: "requested".into() }), DETACH_FLUSH);
                }
                Request::Finish { code, within, done } => {
                    self.close_relay(&Frame::Exit(Exit { code }), within);
                    return Some(done);
                }
            }
        }
        None
    }
}
