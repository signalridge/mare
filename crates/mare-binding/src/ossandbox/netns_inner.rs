//! Inside bubblewrap's network namespace (`mare __netns-proxy --uds <sock> --port <p> -- cmd …`):
//! bind 127.0.0.1:`p`, hand the listener to a bridge process (each connection → the host's Unix
//! socket → mare's proxy), then restrict (seccomp) and exec the command (Apache-2.0). Differences: the port is the
//! host proxy's own (the namespace is empty, so it is free — the proxy variables need no
//! rewriting), and the bridge is double-forked so it is not the command's child (a shell's
//! `wait` never waits for it); it dies with bubblewrap's PID namespace when the command ends.
//!
//! Runs single-threaded (`libc::poll` event loop in the bridge process), so `fork` is safe here.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::netns::unreachable_body;
use super::prexec::{SocketBlock, child_restrict, seccomp_filter};

/// Parsed arguments of the inner half.
#[derive(Debug, PartialEq, Eq)]
enum Args {
    /// capability probe: bind a loopback port and install the filter, then exit 0
    Check,
    Run {
        uds: PathBuf,
        port: u16,
        argv: Vec<String>,
    },
}

fn parse(args: &[String]) -> Result<Args, String> {
    if args == ["--check"] {
        return Ok(Args::Check);
    }
    let (mut uds, mut port) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--uds" => uds = it.next().map(PathBuf::from),
            "--port" => port = it.next().and_then(|p| p.parse::<u16>().ok()).filter(|p| *p != 0),
            "--" => break,
            o => return Err(format!("unknown argument {o}")),
        }
    }
    let argv: Vec<String> = it.cloned().collect();
    if argv.is_empty() {
        return Err("missing command after --".into());
    }
    Ok(Args::Run { uds: uds.ok_or("missing --uds")?, port: port.ok_or("missing or bad --port")?, argv })
}

/// Entry point (`mare __netns-proxy …`): never returns on success (the command replaces this
/// process); on failure prints `mare-sandbox: …` and returns the runner failure code, which
/// [`super::Prepared::start_failure`] reports as "the sandbox failed to start".
pub fn netns_main(args: &[String]) -> i32 {
    let fail = |e: String| {
        eprintln!("{}network bridge: {e}", crate::winsandbox::RUNNER_SIGNATURE);
        crate::winsandbox::RUNNER_FAILURE_EXIT
    };
    let (uds, port, argv) = match parse(args) {
        Ok(Args::Check) => {
            let r = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string()).and_then(|_| restrict());
            return r.map_or_else(fail, |()| 0);
        }
        Ok(Args::Run { uds, port, argv }) => (uds, port, argv),
        Err(e) => return fail(e),
    };
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => return fail(format!("bind 127.0.0.1:{port} in the sandbox's network namespace: {e}")),
    };
    if let Err(e) = spawn_bridge(listener, uds) {
        return fail(format!("start the bridge: {e}"));
    }
    if let Err(e) = restrict() {
        return fail(e);
    }
    use std::os::unix::process::CommandExt;
    let e = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
    // the command itself couldn't be started: report it like a shell would
    eprintln!("{}: {e}", argv[0]);
    if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }
}

/// The command's filter: no AF_UNIX sockets (it can't reach the host's bridge socket or any
/// local daemon:218-240` ProxyRouted) plus the base set. TCP stays: inside
/// the namespace it only reaches the bridge.
fn restrict() -> Result<(), String> {
    let f = seccomp_filter(SocketBlock { unix: true, inet: false, netlink_route: false }).map_err(|e| e.to_string())?;
    child_restrict(None, Some(&f)).map_err(|e| format!("seccomp: {e}"))
}

/// Double fork: the bridge ends up under bubblewrap's PID 1, not as the command's child; this
/// process waits only for the short-lived middle one.
fn spawn_bridge(listener: TcpListener, uds: PathBuf) -> std::io::Result<()> {
    // SAFETY: single-threaded here; the children only call fork/_exit or run the bridge
    let mid = unsafe { libc::fork() };
    if mid < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if mid == 0 {
        // SAFETY: as above
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            quiet_stdio();
            bridge(listener, uds);
        }
        // SAFETY: leave the middle process without running any destructors
        unsafe { libc::_exit(if pid < 0 { 1 } else { 0 }) };
    }
    drop(listener);
    let mut status = 0;
    let waited = loop {
        // SAFETY: waiting for our own child
        let rc = unsafe { libc::waitpid(mid, &mut status, 0) };
        if rc < 0 && std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
            continue;
        }
        break rc;
    };
    if waited < 0 || !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0 {
        return Err(std::io::Error::other("the bridge process did not start"));
    }
    Ok(())
}

/// The bridge holds no terminal or output pipe of the command.
fn quiet_stdio() {
    // SAFETY: plain fd syscalls in the bridge process
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            for fd in 0..3 {
                libc::dup2(null, fd);
            }
            if null > 2 {
                libc::close(null);
            }
        }
    }
}

const MAX_BRIDGE_CONNS: usize = 256;
const BRIDGE_BUF_LEN: usize = 16 * 1024;
const UNREACHABLE_READ_TIMEOUT: Duration = Duration::from_secs(5);

struct IoBuf {
    data: Box<[u8; BRIDGE_BUF_LEN]>,
    off: usize,
    len: usize,
    eof: bool,
    shut: bool,
}

impl IoBuf {
    fn new() -> Self {
        Self { data: Box::new([0u8; BRIDGE_BUF_LEN]), off: 0, len: 0, eof: false, shut: false }
    }

    fn is_empty(&self) -> bool {
        self.off >= self.len
    }

    fn clear(&mut self) {
        self.off = 0;
        self.len = 0;
    }
}

struct ActiveConn {
    tcp: TcpStream,
    unix: UnixStream,
    unix_connecting: bool,
    t2u: IoBuf,
    u2t: IoBuf,
}

enum BridgeConn {
    Active(ActiveConn),
    UnreachableWait { tcp: TcpStream, deadline: Instant, why: String },
    UnreachableWrite { tcp: TcpStream, resp: Vec<u8>, off: usize, deadline: Instant },
}

#[derive(Clone, Copy)]
enum PollRole {
    Stop,
    Listener,
    ActiveTcp(usize),
    ActiveUnix(usize),
    UnreachWait(usize),
    UnreachWrite(usize),
}

fn connect_unix_nonblocking(path: &Path) -> std::io::Result<(UnixStream, bool)> {
    let bytes = path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= addr.sun_path.len() {
        return Err(std::io::Error::new(ErrorKind::InvalidInput, "invalid unix socket path"));
    }
    // SAFETY: valid AF_UNIX non-blocking cloexec socket syscall.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh owned file descriptor just returned by `socket`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    addr.sun_family = libc::AF_UNIX as _;
    for (dst, &b) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = b as _;
    }
    let path_offset = (&raw const addr.sun_path as usize) - (&raw const addr as usize);
    let addr_len = (path_offset + bytes.len() + 1) as libc::socklen_t;
    loop {
        // SAFETY: `addr` and `addr_len` point to an initialized `sockaddr_un`.
        let rc = unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), addr_len) };
        if rc == 0 {
            return Ok((UnixStream::from(fd), false));
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::EINPROGRESS) {
            return Ok((UnixStream::from(fd), true));
        }
        return Err(err);
    }
}

fn socket_so_error(fd: i32) -> i32 {
    let mut err: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: valid integer pointer/length for `getsockopt(SO_ERROR)`.
    let rc = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut err).cast(), &mut len) };
    if rc < 0 { std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO) } else { err }
}

fn pump_read(src: &mut impl Read, buf: &mut IoBuf) {
    if buf.eof || !buf.is_empty() {
        return;
    }
    loop {
        match src.read(&mut buf.data[..]) {
            Ok(0) => {
                buf.eof = true;
                break;
            }
            Ok(n) => {
                buf.off = 0;
                buf.len = n;
                break;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(_) => {
                buf.eof = true;
                break;
            }
        }
    }
}

fn pump_write(dst: &mut impl Write, buf: &mut IoBuf) -> bool {
    while !buf.is_empty() {
        match dst.write(&buf.data[buf.off..buf.len]) {
            Ok(0) => return false,
            Ok(n) => {
                buf.off += n;
                if buf.off == buf.len {
                    buf.clear();
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(_) => return false,
        }
    }
    true
}

fn unreachable_http_bytes(why: &str) -> Vec<u8> {
    let body = unreachable_body(why);
    format!(
        "HTTP/1.1 502 Bad Gateway\r\nx-mare-sandbox: proxy-unreachable\r\ncontent-type: text/plain\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn bridge(listener: TcpListener, uds: PathBuf) -> ! {
    run_bridge_loop(listener, &uds, None);
    // SAFETY: end the bridge process without unwinding into the forked parent's state
    unsafe { libc::_exit(0) }
}

fn run_bridge_loop(listener: TcpListener, uds: &Path, stop_fd: Option<i32>) {
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    let listener_fd = listener.as_raw_fd();
    let mut conns: Vec<BridgeConn> = Vec::new();
    let mut pollfds: Vec<libc::pollfd> = Vec::new();
    let mut roles: Vec<PollRole> = Vec::new();

    loop {
        let now = Instant::now();
        let mut earliest: Option<Instant> = None;
        conns.retain(|c| match c {
            BridgeConn::UnreachableWait { tcp, deadline, .. } | BridgeConn::UnreachableWrite { tcp, deadline, .. } => {
                if now >= *deadline {
                    let _ = tcp.shutdown(Shutdown::Both);
                    false
                } else {
                    earliest = Some(match earliest {
                        Some(prev) if prev < *deadline => prev,
                        _ => *deadline,
                    });
                    true
                }
            }
            BridgeConn::Active(_) => true,
        });

        pollfds.clear();
        roles.clear();
        if let Some(fd) = stop_fd {
            pollfds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
            roles.push(PollRole::Stop);
        }
        if conns.len() < MAX_BRIDGE_CONNS {
            pollfds.push(libc::pollfd { fd: listener_fd, events: libc::POLLIN, revents: 0 });
            roles.push(PollRole::Listener);
        }
        for (idx, conn) in conns.iter().enumerate() {
            match conn {
                BridgeConn::Active(c) => {
                    let mut tcp_ev: libc::c_short = 0;
                    if !c.unix_connecting && !c.t2u.eof && c.t2u.is_empty() {
                        tcp_ev |= libc::POLLIN;
                    }
                    if !c.u2t.is_empty() {
                        tcp_ev |= libc::POLLOUT;
                    }
                    if tcp_ev != 0 {
                        pollfds.push(libc::pollfd { fd: c.tcp.as_raw_fd(), events: tcp_ev, revents: 0 });
                        roles.push(PollRole::ActiveTcp(idx));
                    }

                    let mut unix_ev: libc::c_short = 0;
                    if !c.unix_connecting && !c.u2t.eof && c.u2t.is_empty() {
                        unix_ev |= libc::POLLIN;
                    }
                    if c.unix_connecting || !c.t2u.is_empty() {
                        unix_ev |= libc::POLLOUT;
                    }
                    if unix_ev != 0 {
                        pollfds.push(libc::pollfd { fd: c.unix.as_raw_fd(), events: unix_ev, revents: 0 });
                        roles.push(PollRole::ActiveUnix(idx));
                    }
                }
                BridgeConn::UnreachableWait { tcp, .. } => {
                    pollfds.push(libc::pollfd { fd: tcp.as_raw_fd(), events: libc::POLLIN, revents: 0 });
                    roles.push(PollRole::UnreachWait(idx));
                }
                BridgeConn::UnreachableWrite { tcp, .. } => {
                    pollfds.push(libc::pollfd { fd: tcp.as_raw_fd(), events: libc::POLLOUT, revents: 0 });
                    roles.push(PollRole::UnreachWrite(idx));
                }
            }
        }

        let timeout_ms: libc::c_int = match earliest {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now()).as_millis();
                rem.clamp(1, i32::MAX as u128) as libc::c_int
            }
            None => -1,
        };

        // SAFETY: `pollfds` has `pollfds.len()` valid elements for the duration of the syscall.
        let ready = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, timeout_ms) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        let mut accept_ready = false;
        let mut stop_requested = false;
        let mut tcp_revents = vec![0i16; conns.len()];
        let mut unix_revents = vec![0i16; conns.len()];
        let mut unreach_revents = vec![0i16; conns.len()];
        for (pfd, role) in pollfds.iter().zip(roles.iter().copied()) {
            let rev = pfd.revents;
            if rev == 0 {
                continue;
            }
            match role {
                PollRole::Stop => stop_requested = true,
                PollRole::Listener => accept_ready = true,
                PollRole::ActiveTcp(i) => tcp_revents[i] = rev,
                PollRole::ActiveUnix(i) => unix_revents[i] = rev,
                PollRole::UnreachWait(i) | PollRole::UnreachWrite(i) => unreach_revents[i] = rev,
            }
        }
        if stop_requested {
            break;
        }

        let mut alive = vec![true; conns.len()];
        for (idx, conn) in conns.iter_mut().enumerate() {
            match conn {
                BridgeConn::Active(c) => {
                    let trev = tcp_revents[idx];
                    let urev = unix_revents[idx];
                    if ((trev | urev) & libc::POLLNVAL) != 0 {
                        alive[idx] = false;
                        continue;
                    }
                    if c.unix_connecting && urev != 0 {
                        let so_err = socket_so_error(c.unix.as_raw_fd());
                        if so_err != 0 {
                            let err = std::io::Error::from_raw_os_error(so_err);
                            let why = format!("the host bridge {} is gone ({err})", uds.display());
                            let Ok(tcp) = c.tcp.try_clone() else {
                                alive[idx] = false;
                                continue;
                            };
                            *conn = BridgeConn::UnreachableWait {
                                tcp,
                                deadline: Instant::now() + UNREACHABLE_READ_TIMEOUT,
                                why,
                            };
                            continue;
                        }
                        c.unix_connecting = false;
                    }
                    if !c.unix_connecting {
                        if (trev & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                            pump_read(&mut c.tcp, &mut c.t2u);
                        }
                        if (urev & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                            pump_read(&mut c.unix, &mut c.u2t);
                        }
                        if !c.t2u.is_empty() && !pump_write(&mut c.unix, &mut c.t2u) {
                            c.t2u.clear();
                            c.t2u.eof = true;
                            c.t2u.shut = true;
                        }
                        if !c.u2t.is_empty() && !pump_write(&mut c.tcp, &mut c.u2t) {
                            alive[idx] = false;
                            continue;
                        }
                        if c.t2u.eof && c.t2u.is_empty() && !c.t2u.shut {
                            let _ = c.unix.shutdown(Shutdown::Write);
                            c.t2u.shut = true;
                        }
                        if c.u2t.eof && c.u2t.is_empty() && !c.u2t.shut {
                            let _ = c.tcp.shutdown(Shutdown::Write);
                            c.u2t.shut = true;
                        }
                        if c.t2u.shut && c.u2t.shut {
                            alive[idx] = false;
                        }
                    }
                }
                BridgeConn::UnreachableWait { tcp, deadline, why } => {
                    if unreach_revents[idx] == 0 {
                        continue;
                    }
                    let mut first = [0u8; 1];
                    match tcp.read(&mut first) {
                        Ok(1) if first[0] != 0x05 => {
                            let resp = unreachable_http_bytes(why);
                            let Ok(tcp_c) = tcp.try_clone() else {
                                alive[idx] = false;
                                continue;
                            };
                            *conn = BridgeConn::UnreachableWrite { tcp: tcp_c, resp, off: 0, deadline: *deadline };
                        }
                        Ok(1) | Ok(0) => {
                            let _ = tcp.shutdown(Shutdown::Both);
                            alive[idx] = false;
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {}
                        Err(_) => {
                            let _ = tcp.shutdown(Shutdown::Both);
                            alive[idx] = false;
                        }
                        _ => {}
                    }
                }
                BridgeConn::UnreachableWrite { tcp, resp, off, .. } => {
                    if unreach_revents[idx] == 0 {
                        continue;
                    }
                    while *off < resp.len() {
                        match tcp.write(&resp[*off..]) {
                            Ok(0) => {
                                alive[idx] = false;
                                break;
                            }
                            Ok(n) => *off += n,
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => {
                                alive[idx] = false;
                                break;
                            }
                        }
                    }
                    if *off >= resp.len() {
                        let _ = tcp.shutdown(Shutdown::Both);
                        alive[idx] = false;
                    }
                }
            }
        }
        let mut idx = 0;
        conns.retain(|_| {
            let keep = alive[idx];
            idx += 1;
            keep
        });

        if accept_ready {
            while conns.len() < MAX_BRIDGE_CONNS {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        if tcp.set_nonblocking(true).is_err() {
                            continue;
                        }
                        match connect_unix_nonblocking(uds) {
                            Ok((unix, unix_connecting)) => {
                                conns.push(BridgeConn::Active(ActiveConn {
                                    tcp,
                                    unix,
                                    unix_connecting,
                                    t2u: IoBuf::new(),
                                    u2t: IoBuf::new(),
                                }));
                            }
                            Err(e) => {
                                let why = format!("the host bridge {} is gone ({e})", uds.display());
                                conns.push(BridgeConn::UnreachableWait {
                                    tcp,
                                    deadline: Instant::now() + UNREACHABLE_READ_TIMEOUT,
                                    why,
                                });
                            }
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn arguments() {
        assert_eq!(parse(&s(&["--check"])), Ok(Args::Check));
        assert_eq!(
            parse(&s(&["--uds", "/r/p.sock", "--port", "8080", "--", "curl", "--", "x"])),
            Ok(Args::Run { uds: "/r/p.sock".into(), port: 8080, argv: s(&["curl", "--", "x"]) })
        );
        for bad in [
            &["--uds", "/p", "--port", "0", "--", "x"][..],
            &["--uds", "/p", "--port", "8080", "--"],
            &["--port", "1", "--", "x"],
            &["--bogus"],
        ] {
            assert!(parse(&s(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn poll_bridge_multiplexes_bidirectional_half_close_and_unreachable_502() {
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let uds_path = dir.path().join("proxy.sock");
        let uds = UnixListener::bind(&uds_path).unwrap();
        let tcp_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = tcp_listener.local_addr().unwrap().port();

        // Self-pipe to stop `run_bridge_loop` cleanly when the test completes.
        let mut pipe_fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let (stop_r, stop_w) = (pipe_fds[0], pipe_fds[1]);
        let uds_path_bg = uds_path.clone();
        let bridge_thread = std::thread::spawn(move || {
            run_bridge_loop(tcp_listener, &uds_path_bg, Some(stop_r));
            unsafe {
                libc::close(stop_r);
            }
        });

        // 1. Concurrent half-closed request/response flows across one single-threaded bridge loop.
        let srv_thread = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut conn, _) = uds.accept().unwrap();
                let mut req = Vec::new();
                conn.read_to_end(&mut req).unwrap();
                let mut resp = b"echo:".to_vec();
                resp.extend_from_slice(&req);
                conn.write_all(&resp).unwrap();
                conn.shutdown(Shutdown::Write).unwrap();
            }
        });

        let mut c1 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut c2 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c1.write_all(b"first-payload").unwrap();
        c2.write_all(b"second-payload").unwrap();
        c1.shutdown(Shutdown::Write).unwrap();
        c2.shutdown(Shutdown::Write).unwrap();

        let mut out1 = Vec::new();
        let mut out2 = Vec::new();
        c1.read_to_end(&mut out1).unwrap();
        c2.read_to_end(&mut out2).unwrap();
        assert_eq!(out1, b"echo:first-payload");
        assert_eq!(out2, b"echo:second-payload");
        srv_thread.join().unwrap();

        // 2. When UDS disappears, HTTP clients receive 502 Bad Gateway and SOCKS5 closes cleanly.
        std::fs::remove_file(&uds_path).unwrap();
        let mut c_http = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c_http.write_all(b"GET http://example.test/ HTTP/1.1\r\n\r\n").unwrap();
        let mut http_resp = String::new();
        c_http.read_to_string(&mut http_resp).unwrap();
        assert!(http_resp.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{http_resp:?}");
        assert!(http_resp.contains("x-mare-sandbox: proxy-unreachable"), "{http_resp:?}");

        let mut c_socks = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c_socks.write_all(&[5, 1, 0]).unwrap();
        let mut socks_resp = Vec::new();
        c_socks.read_to_end(&mut socks_resp).unwrap();
        assert!(socks_resp.is_empty(), "SOCKS5 on down UDS should close cleanly: {socks_resp:?}");

        let b = [1u8; 1];
        unsafe {
            libc::write(stop_w, b.as_ptr().cast(), 1);
            libc::close(stop_w);
        }
        bridge_thread.join().unwrap();
    }
}
