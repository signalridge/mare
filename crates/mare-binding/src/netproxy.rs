//! Per-process domain-filtering proxy for sandboxed commands (Apache-2.0).
//!
//! One loopback port speaks both HTTP proxy (CONNECT + absolute-form requests) and SOCKS5
//! (sniffed by the first byte). The seatbelt profile lets the sandboxed process connect only to
//! this port; `HTTP(S)_PROXY`/`ALL_PROXY` point there. Every refusal is recorded so the caller
//! can report a structured `sandbox_denied = "network"` with the host. The host decision itself
//! (rules, approval, resolved-address checks, pinning) is the shared [`crate::netauth`] layer —
//! the same one `mare.http` uses.
//!
//! Plain-HTTP requests are parsed with `httparse` and checked whole: the `Host` header must
//! agree with the absolute-form URL (refuses a host mismatch, Apache-2.0)
//! and is rewritten to the checked authority; duplicate `Host` headers and
//! ambiguous body framing are refused; and each connection carries exactly one request
//! (`Connection: close`), so a keep-alive connection can't smuggle an unchecked second request
//! to another virtual host on the same address. No `Upgrade` over plain HTTP (use CONNECT).

use crate::netauth::{AuthTarget, ProxyRoute, is_local_proxy_host, normalize_host};
pub use crate::netauth::{NetApprover, NetAsk, NetAskOrigin, NetPolicy, approver, is_non_public, set_approver};

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[path = "netproxy_http.rs"]
mod http_proxy;

#[cfg(test)]
use http_proxy::{Body, Refusal, Request, forward_body, parse_request};
use http_proxy::{http, split_host_port};

/// Where the sandbox proxy sends allowed connections: straight to the checked addresses, or — when
/// mare itself runs behind a proxy (`HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` with `http://`,
/// minus `NO_PROXY`, matched by reqwest's own `hyper_util` matcher) — through that upstream proxy.
#[derive(Clone)]
pub struct Upstream(Arc<hyper_util::client::proxy::matcher::Matcher>);

impl Upstream {
    /// mare's own environment.
    pub fn from_env() -> Self {
        Self(Arc::new(hyper_util::client::proxy::matcher::Matcher::from_env()))
    }
    /// An explicit upstream for both schemes (tests, config).
    pub fn fixed(proxy: &str, no_proxy: &str) -> Self {
        Self(Arc::new(
            hyper_util::client::proxy::matcher::Matcher::builder()
                .http(proxy.to_string())
                .https(proxy.to_string())
                .no(no_proxy.to_string())
                .build(),
        ))
    }
    fn for_target(&self, scheme: &str, host: &str, port: u16) -> Option<(String, Option<String>)> {
        let h = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
        let uri: http::Uri = format!("{scheme}://{h}:{port}/").parse().ok()?;
        let i = self.0.intercept(&uri)?;
        // only HTTP upstreams; SOCKS / HTTPS-to-proxy upstreams are refused with a clear error
        let u = i.uri();
        let addr = format!("{}:{}", u.host()?, u.port_u16().unwrap_or(80));
        if u.scheme_str() != Some("http") {
            return Some((format!("unsupported:{}", u.scheme_str().unwrap_or("?")), None));
        }
        let auth = i.basic_auth().and_then(|v| v.to_str().ok()).map(str::to_string);
        Some((addr, auth))
    }
    /// Tunnel upstream policy (`CONNECT` / `SOCKS5`): never infer scheme from destination port.
    pub(super) fn for_tunnel(&self, host: &str, port: u16) -> Option<(String, Option<String>)> {
        self.for_target("https", host, port)
    }
    fn route_for_via(via: Option<&(String, Option<String>)>) -> ProxyRoute {
        let Some((proxy, _)) = via else {
            return ProxyRoute::Direct;
        };
        if proxy.starts_with("unsupported:") {
            return ProxyRoute::RemoteProxy;
        }
        let Ok((proxy_host, _)) = split_host_port(proxy, 80) else {
            return ProxyRoute::RemoteProxy;
        };
        if is_local_proxy_host(&proxy_host) { ProxyRoute::LocalProxy } else { ProxyRoute::RemoteProxy }
    }
}

/// Connect to `target_host:port` through an HTTP `CONNECT` proxy (see [`http_connect_handshake`]).
pub(crate) async fn connect_via_http_proxy(
    proxy: &str,
    auth: Option<&str>,
    target_host: &str,
    port: u16,
) -> std::io::Result<TcpStream> {
    let mut up = TcpStream::connect(proxy).await?;
    http_connect_handshake(&mut up, auth, target_host, port).await?;
    Ok(up)
}

/// Open a `CONNECT` tunnel to `target_host:port` on a stream already connected to an HTTP proxy,
/// sending `Proxy-Authorization` when `auth` is present and reading the response head
/// byte-by-byte so no tunnel payload is consumed.
pub(crate) async fn http_connect_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    up: &mut S,
    auth: Option<&str>,
    target_host: &str,
    port: u16,
) -> std::io::Result<()> {
    let host = target_host.trim_start_matches('[').trim_end_matches(']');
    let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let auth_hdr = auth.map(|a| format!("Proxy-Authorization: {a}\r\n")).unwrap_or_default();
    let req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{auth_hdr}\r\n");
    up.write_all(req.as_bytes()).await?;
    up.flush().await?;
    // read the upstream's response head byte by byte (nothing of the tunnel may be consumed)
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if up.read(&mut b).await? == 0 || head.len() > 16 * 1024 {
            return Err(std::io::Error::other("upstream proxy closed the CONNECT"));
        }
        head.push(b[0]);
    }
    let status = String::from_utf8_lossy(&head);
    let code = status.split_whitespace().nth(1).unwrap_or("");
    if code != "200" {
        return Err(std::io::Error::other(format!(
            "upstream proxy refused CONNECT {authority}: {}",
            status.lines().next().unwrap_or("")
        )));
    }
    Ok(())
}

/// Connect through an HTTP `CONNECT` proxy using pre-authorized `addrs` (IP + port) in order,
/// so the upstream proxy cannot re-resolve or DNS-rebind the target.
pub(crate) async fn connect_via_http_proxy_pinned(
    proxy: &str,
    auth: Option<&str>,
    addrs: &[std::net::SocketAddr],
) -> std::io::Result<TcpStream> {
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "by-name upstream proxy routing is disabled when allow_local = false",
        ));
    }
    let mut last_err = None;
    for addr in addrs {
        let ip_str = addr.ip().to_string();
        match connect_via_http_proxy(proxy, auth, &ip_str, addr.port()).await {
            Ok(up) => return Ok(up),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("no pinned addresses available")))
}

/// Connect to an allowed target: directly to the checked addresses, or via a CONNECT through
/// the upstream proxy. When `pin_via_ip` is true (`allow_local = false`), upstream CONNECT uses
/// the pinned IP address(es) from authorization so the proxy cannot re-resolve or rebind.
async fn connect_target(
    via: Option<(String, Option<String>)>,
    host: &str,
    port: u16,
    addrs: &[std::net::SocketAddr],
    pin_via_ip: bool,
) -> std::io::Result<TcpStream> {
    let Some((proxy, auth)) = via else { return TcpStream::connect(addrs).await };
    if let Some(s) = proxy.strip_prefix("unsupported:") {
        return Err(std::io::Error::other(format!("upstream proxy scheme {s} is not supported (use http://)")));
    }
    if !pin_via_ip {
        return connect_via_http_proxy(&proxy, auth.as_deref(), host, port).await;
    }
    connect_via_http_proxy_pinned(&proxy, auth.as_deref(), addrs).await
}

const MAX_CONCURRENT_CLIENTS: usize = 256;
const MAX_DENIED_RECORDS: usize = 256;
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Clone, Copy)]
struct ProxyLimits {
    max_clients: usize,
    handshake_timeout: std::time::Duration,
}

impl Default for ProxyLimits {
    fn default() -> Self {
        Self { max_clients: MAX_CONCURRENT_CLIENTS, handshake_timeout: HANDSHAKE_TIMEOUT }
    }
}

/// A running proxy; stops when the last handle drops.
pub struct ProxyHandle {
    port: u16,
    denied: Arc<Mutex<Vec<(String, String)>>>,
    task: tokio::task::AbortHandle,
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ProxyHandle {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Whether at least one host refusal has been recorded.
    pub fn has_denied(&self) -> bool {
        !self.denied.lock().unwrap().is_empty()
    }

    /// The earliest refused host and reason without cloning the entire denial log.
    pub fn first_denied(&self) -> Option<(String, String)> {
        self.denied.lock().unwrap().first().cloned()
    }

    /// Hosts refused so far, with reasons (first refusal first, capped at `MAX_DENIED_RECORDS`).
    pub fn denied(&self) -> Vec<(String, String)> {
        self.denied.lock().unwrap().clone()
    }

    pub fn env(&self) -> Vec<(String, String)> {
        let http = format!("http://127.0.0.1:{}", self.port);
        let socks = format!("socks5h://127.0.0.1:{}", self.port);
        let mut v = vec![];
        for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            v.push((k.to_string(), http.clone()));
        }
        for k in ["ALL_PROXY", "all_proxy"] {
            v.push((k.to_string(), socks.clone()));
        }
        for k in ["NO_PROXY", "no_proxy"] {
            v.push((k.to_string(), String::new()));
        }
        v
    }

    /// Bind synchronously (callable from sync Lua functions); must run inside a tokio runtime.
    pub fn start(policy: NetPolicy) -> std::io::Result<Self> {
        Self::start_in(policy, None)
    }

    /// Like [`Self::start`], binding inside `range` (inclusive) when given — the Windows enhanced
    /// tier's WFP filters only let the sandbox account reach those loopback ports.
    pub fn start_in(policy: NetPolicy, range: Option<(u16, u16)>) -> std::io::Result<Self> {
        Self::start_in_with_approver(policy, range, None)
    }

    /// Like [`Self::start_in`], binding network approval requests to `approver`.
    pub fn start_in_with_approver(
        policy: NetPolicy,
        range: Option<(u16, u16)>,
        approver: Option<NetApprover>,
    ) -> std::io::Result<Self> {
        Self::start_with_approver(policy, range, Some(Upstream::from_env()), approver)
    }

    /// Full form: `upstream` = where allowed connections go (None = always direct).
    #[cfg(any(test, feature = "test-support"))]
    pub fn start_with(
        policy: NetPolicy,
        range: Option<(u16, u16)>,
        upstream: Option<Upstream>,
    ) -> std::io::Result<Self> {
        Self::start_with_approver(policy, range, upstream, None)
    }

    /// Full form with explicit session/invocation network approver.
    pub fn start_with_approver(
        policy: NetPolicy,
        range: Option<(u16, u16)>,
        upstream: Option<Upstream>,
        approver: Option<NetApprover>,
    ) -> std::io::Result<Self> {
        Self::start_with_limits(policy, range, upstream, approver, ProxyLimits::default())
    }

    fn start_with_limits(
        policy: NetPolicy,
        range: Option<(u16, u16)>,
        upstream: Option<Upstream>,
        approver: Option<NetApprover>,
        limits: ProxyLimits,
    ) -> std::io::Result<Self> {
        let std_listener = match range {
            None => std::net::TcpListener::bind(("127.0.0.1", 0))?,
            Some((lo, hi)) => {
                (lo..=hi).find_map(|p| std::net::TcpListener::bind(("127.0.0.1", p)).ok()).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        format!("no free port in {lo}-{hi} for the sandbox proxy"),
                    )
                })?
            }
        };
        std_listener.set_nonblocking(true)?;
        let port = std_listener.local_addr()?.port();
        let listener = TcpListener::from_std(std_listener)?;
        let denied = Arc::new(Mutex::new(vec![]));
        let policy = Arc::new(policy);
        let d2 = denied.clone();
        let slots = Arc::new(tokio::sync::Semaphore::new(limits.max_clients));
        let task = tokio::spawn(async move {
            // The proxy owns its client tasks too: dropping the handle closes their sockets and
            // releases pending approvals, instead of leaving detached connections alive.
            let mut clients = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((sock, _)) = accepted else { break };
                        while clients.try_join_next().is_some() {}
                        let Ok(permit) = slots.clone().try_acquire_owned() else {
                            drop(sock);
                            continue;
                        };
                        let (p, d, u, a) = (policy.clone(), d2.clone(), upstream.clone(), approver.clone());
                        let timeout = limits.handshake_timeout;
                        clients.spawn(async move {
                            let _permit = permit;
                            let _ = serve(sock, p, d, u, a, timeout).await;
                        });
                    }
                    _ = clients.join_next(), if !clients.is_empty() => {}
                }
            }
        })
        .abort_handle();
        Ok(Self { port, denied, task })
    }
}

type Denied = Arc<Mutex<Vec<(String, String)>>>;

async fn serve(
    sock: TcpStream,
    policy: Arc<NetPolicy>,
    denied: Denied,
    up: Option<Upstream>,
    approver: Option<NetApprover>,
    handshake_timeout: std::time::Duration,
) -> std::io::Result<()> {
    let mut first = [0u8; 1];
    let n = tokio::time::timeout(handshake_timeout, sock.peek(&mut first))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "proxy initial peek timed out"))??;
    if n == 0 {
        return Ok(());
    }
    if first[0] == 0x05 {
        socks5(sock, &policy, &denied, up.as_ref(), approver.as_ref(), handshake_timeout).await
    } else {
        http(sock, &policy, &denied, up.as_ref(), approver.as_ref(), handshake_timeout).await
    }
}

fn record(denied: &Denied, host: &str, reason: &str) {
    tracing::info!(host, reason, "sandbox proxy denied");
    let mut guard = denied.lock().unwrap();
    if guard.len() < MAX_DENIED_RECORDS {
        guard.push((normalize_host(host), reason.to_string()));
    }
}

/// Write a short plain-text response and close (every proxy-generated response closes).
async fn respond(w: &mut (impl AsyncWriteExt + Unpin), status: &str, extra: &str, body: &str) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\n{extra}content-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    w.write_all(resp.as_bytes()).await
}

async fn forbid(
    w: &mut (impl AsyncWriteExt + Unpin),
    denied: &Denied,
    host: &str,
    reason: &str,
) -> std::io::Result<()> {
    record(denied, host, reason);
    let body = format!("blocked by mare sandbox network policy: {reason}\n");
    respond(w, "403 Forbidden", "x-mare-sandbox: denied\r\n", &body).await
}

async fn socks5(
    mut sock: TcpStream,
    policy: &NetPolicy,
    denied: &Denied,
    upstream: Option<&Upstream>,
    approver: Option<&NetApprover>,
    handshake_timeout: std::time::Duration,
) -> std::io::Result<()> {
    enum SocksParse {
        Host(u8, String, u16),
        InvalidAtyp,
    }
    let parsed = tokio::time::timeout(handshake_timeout, async {
        // greeting: VER NMETHODS METHODS… → no auth
        let mut hdr = [0u8; 2];
        sock.read_exact(&mut hdr).await?;
        let mut methods = vec![0u8; hdr[1] as usize];
        sock.read_exact(&mut methods).await?;
        sock.write_all(&[5, 0]).await?;
        // request: VER CMD RSV ATYP ADDR PORT
        let mut req = [0u8; 4];
        sock.read_exact(&mut req).await?;
        let host = match req[3] {
            1 => {
                let mut a = [0u8; 4];
                sock.read_exact(&mut a).await?;
                Ipv4Addr::from(a).to_string()
            }
            3 => {
                let mut n = [0u8; 1];
                sock.read_exact(&mut n).await?;
                let mut d = vec![0u8; n[0] as usize];
                sock.read_exact(&mut d).await?;
                String::from_utf8_lossy(&d).into_owned()
            }
            4 => {
                let mut a = [0u8; 16];
                sock.read_exact(&mut a).await?;
                Ipv6Addr::from(a).to_string()
            }
            _ => return Ok(SocksParse::InvalidAtyp),
        };
        let mut p = [0u8; 2];
        sock.read_exact(&mut p).await?;
        Ok::<_, std::io::Error>(SocksParse::Host(req[1], host, u16::from_be_bytes(p)))
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "SOCKS5 handshake timed out"))??;

    let (cmd, host, port) = match parsed {
        SocksParse::InvalidAtyp => return sock.write_all(&[5, 8, 0, 1, 0, 0, 0, 0, 0, 0]).await,
        SocksParse::Host(cmd, host, port) => (cmd, host, port),
    };
    if cmd != 1 {
        // only CONNECT
        return sock.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await;
    }
    let via = upstream.and_then(|u| u.for_tunnel(&host, port));
    let route = Upstream::route_for_via(via.as_ref());
    let target = match policy.authorize_target(&host, port, approver, route, policy.fake_ip).await {
        Ok(t) => t,
        Err(reason) => {
            record(denied, &host, &reason);
            // 0x02: connection not allowed by ruleset
            return sock.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        }
    };
    let addrs = match &target {
        AuthTarget::Pinned(a) => a.as_slice(),
        AuthTarget::ViaLocalProxyByName => &[],
    };
    let Ok(mut up) = connect_target(via, &host, port, addrs, !policy.allows_local()).await else {
        return sock.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
    };
    sock.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    tokio::io::copy_bidirectional(&mut sock, &mut up).await?;
    Ok(())
}

#[cfg(test)]
#[path = "netproxy_tests.rs"]
mod tests;
