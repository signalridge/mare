//! Per-process domain-filtering proxy for sandboxed commands (SPEC §5.9). Host policy, wildcard
//! and non-public-address rules adapted from Codex `codex-rs/network-proxy` (`policy.rs`,
//! Apache-2.0 — see THIRD_PARTY_NOTICES.md).
//!
//! One loopback port speaks both HTTP proxy (CONNECT + absolute-form requests) and SOCKS5
//! (sniffed by the first byte). The seatbelt profile lets the sandboxed process connect only to
//! this port; `HTTP(S)_PROXY`/`ALL_PROXY` point there. Every refusal is recorded so the caller
//! can report a structured `sandbox_denied = "network"` with the host. The host decision itself
//! (rules, approval, resolved-address checks, pinning) is the shared [`crate::netauth`] layer —
//! the same one `mare.http` uses (SPEC §3.6 part 2.5).
//!
//! Plain-HTTP requests are parsed with `httparse` and checked whole: the `Host` header must
//! agree with the absolute-form URL (Codex `network-proxy/src/mitm.rs` refuses a host mismatch the
//! same way, Apache-2.0) and is rewritten to the checked authority; duplicate `Host` headers and
//! ambiguous body framing are refused; and each connection carries exactly one request
//! (`Connection: close`), so a keep-alive connection can't smuggle an unchecked second request
//! to another virtual host on the same address. No `Upgrade` over plain HTTP (use CONNECT).

use crate::netauth::{AuthTarget, ProxyRoute, is_local_proxy_host, normalize_host};
pub use crate::netauth::{NetApprover, NetAsk, NetPolicy, approver, is_non_public, set_approver};

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// Where the sandbox proxy sends allowed connections (Codex `network-proxy` `UpstreamClient`,
/// Apache-2.0): straight to the checked addresses, or — when mare itself runs behind a proxy
/// (`HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` with `http://`, minus `NO_PROXY`, matched by
/// reqwest's own `hyper_util` matcher) — through that upstream proxy.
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
    fn route_for_via(via: Option<&(String, Option<String>)>) -> ProxyRoute {
        let Some((proxy, _)) = via else {
            return ProxyRoute::Direct;
        };
        if proxy.starts_with("unsupported:") {
            return ProxyRoute::RemoteProxy;
        }
        let (proxy_host, _) = split_host_port(proxy, 80);
        if is_local_proxy_host(&proxy_host) { ProxyRoute::LocalProxy } else { ProxyRoute::RemoteProxy }
    }
}

/// Connect to `target_host:port` through an HTTP `CONNECT` proxy, sending `Proxy-Authorization`
/// when `auth` is present and reading the response head byte-by-byte so no tunnel payload is
/// consumed.
pub(crate) async fn connect_via_http_proxy(
    proxy: &str,
    auth: Option<&str>,
    target_host: &str,
    port: u16,
) -> std::io::Result<TcpStream> {
    let mut up = TcpStream::connect(proxy).await?;
    let host = target_host.trim_start_matches('[').trim_end_matches(']');
    let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let auth_hdr = auth.map(|a| format!("Proxy-Authorization: {a}\r\n")).unwrap_or_default();
    let req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{auth_hdr}\r\n");
    up.write_all(req.as_bytes()).await?;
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
    Ok(up)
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

    /// Hosts refused so far, with reasons (first refusal first).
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
        let task = tokio::spawn(async move {
            // The proxy owns its client tasks too: dropping the handle closes their sockets and
            // releases pending approvals, instead of leaving detached connections alive.
            let mut clients = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((sock, _)) = accepted else { break };
                        let (p, d, u, a) = (policy.clone(), d2.clone(), upstream.clone(), approver.clone());
                        clients.spawn(async move { let _ = serve(sock, p, d, u, a).await; });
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
) -> std::io::Result<()> {
    let mut first = [0u8; 1];
    if sock.peek(&mut first).await? == 0 {
        return Ok(());
    }
    if first[0] == 0x05 {
        socks5(sock, &policy, &denied, up.as_ref(), approver.as_ref()).await
    } else {
        http(sock, &policy, &denied, up.as_ref(), approver.as_ref()).await
    }
}

fn record(denied: &Denied, host: &str, reason: &str) {
    tracing::info!(host, reason, "sandbox proxy denied");
    denied.lock().unwrap().push((normalize_host(host), reason.to_string()));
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

/// How the request body after the head is delimited (RFC 9112 §6).
#[derive(Debug, PartialEq)]
enum Body {
    None,
    Length(u64),
    Chunked,
}

/// A parsed, checked HTTP/1.x proxy request (one per client connection).
#[derive(Debug, PartialEq)]
enum Request {
    /// `CONNECT host:port`: a tunnel to the checked target
    Connect { host: String, port: u16 },
    /// a plain-HTTP request, rewritten for the origin server: the head to send and its body framing
    Forward { host: String, port: u16, head: String, body: Body },
}

/// Why a request head is refused: `Bad` (400, malformed or ambiguous) or `Mismatch` (403: the
/// `Host` header names another host than the request target — Host-header fronting).
#[derive(Debug, PartialEq)]
enum Refusal {
    Bad(&'static str),
    Mismatch { target: String, host_header: String },
}

/// Headers never forwarded: hop-by-hop ones (RFC 9110 §7.6.1) and the proxy's own. `Host` is
/// replaced by the checked authority; `Connection: close` is always sent.
const DROPPED: &[&str] = &[
    "host",
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authorization",
    "proxy-authenticate",
    "te",
    "trailer",
    "upgrade",
];

/// Parse and check one request head with `httparse` (SPEC §3.6 part 2.5). Every form names its
/// target exactly once: `CONNECT host:port`, the absolute-form URL's authority, or (origin-form)
/// the single `Host` header. A `Host` header that disagrees with the URL authority is refused,
/// as are duplicate `Host` headers and ambiguous body framing (request smuggling). Forwarded
/// requests carry `Host: <checked authority>` and `Connection: close`: one request per
/// connection, so a keep-alive connection can never carry a second, unchecked request.
fn parse_request(head: &[u8]) -> Result<Request, Refusal> {
    let mut headers = [httparse::EMPTY_HEADER; 128];
    let mut req = httparse::Request::new(&mut headers);
    match req.parse(head) {
        Ok(httparse::Status::Complete(_)) => {}
        Ok(httparse::Status::Partial) => return Err(Refusal::Bad("incomplete request head")),
        Err(_) => return Err(Refusal::Bad("malformed request head")),
    }
    let (Some(method), Some(target), Some(version)) = (req.method, req.path, req.version) else {
        return Err(Refusal::Bad("malformed request line"));
    };
    let header = |name: &'static str| req.headers.iter().filter(move |h| h.name.eq_ignore_ascii_case(name));
    let mut hosts = header("host");
    let host_header = hosts.next().map(|h| String::from_utf8_lossy(h.value).trim().to_string());
    if hosts.next().is_some() {
        return Err(Refusal::Bad("more than one Host header"));
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(target, 443);
        if host.is_empty() {
            return Err(Refusal::Bad("CONNECT needs host:port"));
        }
        return Ok(Request::Connect { host, port });
    }
    let (host, port, path) = if target.starts_with('/') {
        // origin-form: the Host header is the target
        let Some(h) = host_header.as_deref().filter(|h| !h.is_empty()) else {
            return Err(Refusal::Bad("missing Host header"));
        };
        let (host, port) = split_host_port(h, 80);
        (host, port, target.to_string())
    } else {
        let Ok(u) = url::Url::parse(target) else { return Err(Refusal::Bad("bad request target")) };
        if u.scheme() != "http" {
            return Err(Refusal::Bad("only http:// requests can be proxied without CONNECT"));
        }
        let host = match u.host() {
            Some(url::Host::Domain(d)) => d.to_string(),
            Some(url::Host::Ipv4(a)) => a.to_string(),
            Some(url::Host::Ipv6(a)) => a.to_string(),
            None => return Err(Refusal::Bad("request target has no host")),
        };
        let port = u.port_or_known_default().unwrap_or(80);
        if let Some(h) = host_header.as_deref().filter(|h| !h.is_empty()) {
            let (hh, hp) = split_host_port(h, 80);
            if normalize_host(&hh) != normalize_host(&host) || hp != port {
                return Err(Refusal::Mismatch { target: host, host_header: h.to_string() });
            }
        }
        let path = match u.query() {
            Some(q) => format!("{}?{q}", u.path()),
            None => u.path().to_string(),
        };
        (host, port, path)
    };
    if host.is_empty() {
        return Err(Refusal::Bad("empty host"));
    }
    // body framing: Transfer-Encoding (only plain `chunked`) or one Content-Length, never both
    let te: Vec<String> =
        header("transfer-encoding").map(|h| String::from_utf8_lossy(h.value).trim().to_ascii_lowercase()).collect();
    let mut cls = header("content-length").map(|h| String::from_utf8_lossy(h.value).trim().to_string());
    let cl = cls.next();
    if cls.any(|c| Some(&c) != cl.as_ref()) {
        return Err(Refusal::Bad("conflicting Content-Length headers"));
    }
    let body = match (te.is_empty(), cl) {
        (false, Some(_)) => return Err(Refusal::Bad("both Transfer-Encoding and Content-Length")),
        (false, None) if te.len() == 1 && te[0] == "chunked" => Body::Chunked,
        (false, None) => return Err(Refusal::Bad("unsupported Transfer-Encoding")),
        (true, Some(c)) => match c.parse::<u64>() {
            Ok(0) => Body::None,
            Ok(n) => Body::Length(n),
            Err(_) => return Err(Refusal::Bad("bad Content-Length")),
        },
        (true, None) => Body::None,
    };
    // headers named in Connection are hop-by-hop too
    let listed: Vec<String> = header("connection")
        .flat_map(|h| {
            String::from_utf8_lossy(h.value).split(',').map(|t| t.trim().to_ascii_lowercase()).collect::<Vec<_>>()
        })
        .collect();
    let authority = {
        let h = if host.contains(':') { format!("[{host}]") } else { host.clone() };
        if port == 80 { h } else { format!("{h}:{port}") }
    };
    let mut out = format!("{method} {path} HTTP/1.{version}\r\nHost: {authority}\r\n");
    for h in req.headers.iter() {
        let k = h.name.to_ascii_lowercase();
        if DROPPED.contains(&k.as_str()) || listed.contains(&k) {
            continue;
        }
        out.push_str(h.name);
        out.push_str(": ");
        out.push_str(&String::from_utf8_lossy(h.value));
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    Ok(Request::Forward { host, port, head: out, body })
}

/// Copy exactly one request body from `r` to `w` (nothing after it: a pipelined second request
/// is never forwarded).
async fn forward_body(
    r: &mut (impl AsyncBufReadExt + Unpin),
    w: &mut (impl AsyncWriteExt + Unpin),
    body: &Body,
) -> std::io::Result<()> {
    match body {
        Body::None => {}
        Body::Length(n) => {
            let copied = tokio::io::copy(&mut r.take(*n), w).await?;
            if copied != *n {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "request body cut short"));
            }
        }
        Body::Chunked => loop {
            // chunk-size [; ext] CRLF, data CRLF … 0 CRLF, trailers, CRLF
            let mut line = Vec::new();
            if r.read_until(b'\n', &mut line).await? == 0 || line.len() > 4096 {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad chunk header"));
            }
            w.write_all(&line).await?;
            let text = String::from_utf8_lossy(&line);
            let size = text.split(';').next().unwrap_or("").trim();
            let n = u64::from_str_radix(size, 16)
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad chunk size"))?;
            if n == 0 {
                loop {
                    let mut t = Vec::new();
                    if r.read_until(b'\n', &mut t).await? == 0 || t.len() > 8192 {
                        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad chunk trailer"));
                    }
                    w.write_all(&t).await?;
                    if t == b"\r\n" || t == b"\n" {
                        break;
                    }
                }
                break;
            }
            // the data and its CRLF
            let want = n + 2;
            if tokio::io::copy(&mut r.take(want), w).await? != want {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "chunk cut short"));
            }
        },
    }
    w.flush().await
}

async fn http(
    sock: TcpStream,
    policy: &NetPolicy,
    denied: &Denied,
    upstream: Option<&Upstream>,
    approver: Option<&NetApprover>,
) -> std::io::Result<()> {
    let mut r = BufReader::new(sock);
    let mut head = Vec::new();
    loop {
        let n = r.read_until(b'\n', &mut head).await?;
        if n == 0 || head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            break;
        }
        if head.len() > 64 * 1024 {
            return respond(r.get_mut(), "431 Request Header Fields Too Large", "", "request head too large\n").await;
        }
    }
    let req = match parse_request(&head) {
        Ok(req) => req,
        Err(Refusal::Bad(why)) => return respond(r.get_mut(), "400 Bad Request", "", &format!("{why}\n")).await,
        Err(Refusal::Mismatch { target, host_header }) => {
            let reason = format!("Host header `{host_header}` does not match the request target `{target}`");
            return forbid(r.get_mut(), denied, &host_header, &reason).await;
        }
    };
    let (host, port, scheme) = match &req {
        Request::Connect { host, port } => (host.clone(), *port, if *port == 80 { "http" } else { "https" }),
        Request::Forward { host, port, .. } => (host.clone(), *port, "http"),
    };
    let via = upstream.and_then(|u| u.for_target(scheme, &host, port));
    let route = Upstream::route_for_via(via.as_ref());
    let target = match policy.authorize_target(&host, port, approver, route, policy.fake_ip).await {
        Ok(t) => t,
        Err(reason) => return forbid(r.get_mut(), denied, &host, &reason).await,
    };
    let addrs = match &target {
        AuthTarget::Pinned(a) => a.as_slice(),
        AuthTarget::ViaLocalProxyByName => &[],
    };
    let mut up = match connect_target(via, &host, port, addrs, !policy.allows_local()).await {
        Ok(s) => s,
        Err(e) => return respond(r.get_mut(), "502 Bad Gateway", "", &format!("mare sandbox proxy: {e}\n")).await,
    };
    match req {
        Request::Connect { .. } => {
            // a tunnel to the checked address: what flows inside is opaque (SPEC §3.6 part 2.5)
            let buffered = r.buffer().to_vec();
            let mut client = r.into_inner();
            client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
            up.write_all(&buffered).await?;
            tokio::io::copy_bidirectional(&mut client, &mut up).await?;
        }
        Request::Forward { head, body, .. } => {
            up.write_all(head.as_bytes()).await?;
            let buffered = r.buffer().to_vec();
            let (cr, mut cw) = r.into_inner().into_split();
            let mut cr = BufReader::new(std::io::Cursor::new(buffered).chain(cr));
            let (mut ur, mut uw) = up.into_split();
            // the response streams back while the body goes up (Expect: 100-continue); once the
            // origin closes (it must: Connection: close) the client connection closes too
            let recv = async {
                tokio::io::copy(&mut ur, &mut cw).await?;
                cw.shutdown().await
            };
            tokio::pin!(recv);
            tokio::select! {
                res = &mut recv => return res,
                s = forward_body(&mut cr, &mut uw, &body) => s?,
            }
            recv.await?;
        }
    }
    Ok(())
}

fn split_host_port(s: &str, default: u16) -> (String, u16) {
    if let Some(rest) = s.strip_prefix('[')
        && let Some((h, p)) = rest.split_once(']')
    {
        return (h.to_string(), p.trim_start_matches(':').parse().unwrap_or(default));
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h.to_string(), p.parse().unwrap_or(default)),
        _ => (s.to_string(), default),
    }
}

async fn socks5(
    mut sock: TcpStream,
    policy: &NetPolicy,
    denied: &Denied,
    upstream: Option<&Upstream>,
    approver: Option<&NetApprover>,
) -> std::io::Result<()> {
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
        _ => return sock.write_all(&[5, 8, 0, 1, 0, 0, 0, 0, 0, 0]).await,
    };
    let mut p = [0u8; 2];
    sock.read_exact(&mut p).await?;
    let port = u16::from_be_bytes(p);
    if req[1] != 1 {
        // only CONNECT
        return sock.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await;
    }
    let via = upstream.and_then(|u| u.for_target(if port == 80 { "http" } else { "https" }, &host, port));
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
mod tests {
    use super::*;

    fn fwd(head: &str) -> (String, u16, String, Body) {
        match parse_request(head.as_bytes()) {
            Ok(Request::Forward { host, port, head, body }) => (host, port, head, body),
            r => panic!("{r:?}"),
        }
    }

    #[test]
    fn every_request_form_names_one_checked_target() {
        assert_eq!(
            parse_request(b"CONNECT example.com:8443 HTTP/1.1\r\nHost: other\r\n\r\n"),
            Ok(Request::Connect { host: "example.com".into(), port: 8443 })
        );
        // absolute-form: Host rewritten to the URL authority, Connection forced to close, proxy and
        // hop-by-hop headers (and those listed in Connection) dropped
        let (h, p, head, body) =
            fwd("GET http://Example.com/a?b=1 HTTP/1.1\r\nHost: example.com:80\r\nConnection: keep-alive, X-Hop\r\n\
             X-Hop: 1\r\nProxy-Authorization: x\r\nAccept: */*\r\n\r\n");
        assert_eq!((h.as_str(), p, body), ("example.com", 80, Body::None));
        assert_eq!(head, "GET /a?b=1 HTTP/1.1\r\nHost: example.com\r\nAccept: */*\r\nConnection: close\r\n\r\n");
        // no Host header: the URL authority is sent
        let (_, p, head, _) = fwd("GET http://[::1]:8080/ HTTP/1.0\r\n\r\n");
        assert_eq!(p, 8080);
        assert!(head.starts_with("GET / HTTP/1.0\r\nHost: [::1]:8080\r\n"), "{head}");
        // origin-form: the Host header is the target
        let (h, p, _, _) = fwd("GET /x HTTP/1.1\r\nHost: api.test:81\r\n\r\n");
        assert_eq!((h.as_str(), p), ("api.test", 81));
    }

    #[test]
    fn fronting_duplicates_and_smuggling_are_refused() {
        // Host-header fronting: the URL is checked, so the Host must name the same authority
        assert!(matches!(
            parse_request(b"GET http://allowed.test/ HTTP/1.1\r\nHost: evil.test\r\n\r\n"),
            Err(Refusal::Mismatch { .. })
        ));
        assert!(matches!(
            parse_request(b"GET http://allowed.test/ HTTP/1.1\r\nHost: allowed.test:8080\r\n\r\n"),
            Err(Refusal::Mismatch { .. })
        ));
        for bad in [
            "GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\nHost: b.test\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: a.test\r\nhost: b.test\r\n\r\n",
            "GET / HTTP/1.1\r\n\r\n",
            "POST http://a.test/ HTTP/1.1\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n",
            "POST http://a.test/ HTTP/1.1\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\n",
            "POST http://a.test/ HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
            "GET https://a.test/ HTTP/1.1\r\n\r\n",
            "GET http://a.test/ HTTP/1.1\r\nBad Header\r\n\r\n",
        ] {
            assert!(matches!(parse_request(bad.as_bytes()), Err(Refusal::Bad(_))), "{bad}");
        }
        assert_eq!(fwd("POST http://a.test/ HTTP/1.1\r\nContent-Length: 5\r\n\r\n").3, Body::Length(5));
        assert_eq!(fwd("POST http://a.test/ HTTP/1.1\r\nTransfer-Encoding: Chunked\r\n\r\n").3, Body::Chunked);
    }

    #[tokio::test]
    async fn exactly_one_body_is_forwarded() {
        let mut src = BufReader::new(&b"3\r\nabc\r\n0\r\nX-T: 1\r\n\r\nGET http://evil.test/ HTTP/1.1\r\n\r\n"[..]);
        let mut out = Vec::new();
        forward_body(&mut src, &mut out, &Body::Chunked).await.unwrap();
        assert_eq!(out, b"3\r\nabc\r\n0\r\nX-T: 1\r\n\r\n");
        let mut src = BufReader::new(&b"helloGET / HTTP/1.1\r\n\r\n"[..]);
        let mut out = Vec::new();
        forward_body(&mut src, &mut out, &Body::Length(5)).await.unwrap();
        assert_eq!(out, b"hello");
        let mut src = BufReader::new(&b"hi"[..]);
        assert!(forward_body(&mut src, &mut Vec::new(), &Body::Length(5)).await.is_err());
    }

    #[tokio::test]
    async fn fake_ip_http_forward_on_non_80_port_uses_same_http_proxy_for_auth_and_connect() {
        let _guard = crate::netauth::RESOLVER_TEST_LOCK.lock().await;
        crate::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
            "fake.test".to_string(),
            vec!["198.18.0.5".parse().unwrap()],
        )])));

        // Local HTTP_PROXY mock: expects CONNECT fake.test:8443 then GET /hello, replies "via-local".
        let local_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_port = local_listener.local_addr().unwrap().port();
        let seen_connect = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_c = seen_connect.clone();
        let mock_task = tokio::spawn(async move {
            while let Ok((sock, _)) = local_listener.accept().await {
                let seen_c = seen_c.clone();
                tokio::spawn(async move {
                    let mut r = BufReader::new(sock);
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    seen_c.lock().unwrap().push(line.trim().to_string());
                    loop {
                        let mut h = String::new();
                        if r.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                            break;
                        }
                    }
                    let mut sock = r.into_inner();
                    let _ = sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                    let mut r = BufReader::new(sock);
                    loop {
                        let mut h = String::new();
                        if r.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                            break;
                        }
                    }
                    let mut sock = r.into_inner();
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nvia-local")
                        .await;
                });
            }
        });

        let upstream = Upstream(Arc::new(
            hyper_util::client::proxy::matcher::Matcher::builder()
                .http(format!("http://127.0.0.1:{local_port}"))
                .https("http://remote.invalid:8080".to_string())
                .build(),
        ));
        let mut policy = {
            let lua = mlua::Lua::new();
            let t: mlua::Table = lua.load(r#"return { allow = { "fake.test" }, allow_local = true }"#).eval().unwrap();
            NetPolicy::from_lua(&t).unwrap()
        };
        policy.fake_ip = crate::netauth::FakeIpMode::Auto;
        let proxy = ProxyHandle::start_with(policy, None, Some(upstream.clone())).unwrap();

        // 1. Plain HTTP forward on port 8443: authorized via HTTP_PROXY (local), must connect via HTTP_PROXY (local).
        let mut s = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
        s.write_all(b"GET http://fake.test:8443/hello HTTP/1.1\r\nHost: fake.test:8443\r\n\r\n").await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 200 OK\r\n") && resp.ends_with("via-local"),
            "expected 200 via-local, got: {resp:?}"
        );
        assert!(
            seen_connect.lock().unwrap().iter().any(|l| l == "CONNECT fake.test:8443 HTTP/1.1"),
            "expected CONNECT to local HTTP_PROXY, got: {:?}",
            seen_connect.lock().unwrap()
        );
        assert!(proxy.denied().is_empty(), "unexpected denials: {:?}", proxy.denied());

        // 2. CONNECT on port 8443 with allow_local = false: uses HTTPS_PROXY (remote), so fake-IP must be refused (403).
        let mut strict_policy = {
            let lua = mlua::Lua::new();
            let t: mlua::Table = lua.load(r#"return { allow = { "fake.test" } }"#).eval().unwrap();
            NetPolicy::from_lua(&t).unwrap()
        };
        strict_policy.fake_ip = crate::netauth::FakeIpMode::Auto;
        let strict_proxy = ProxyHandle::start_with(strict_policy, None, Some(upstream)).unwrap();
        let mut s2 = TcpStream::connect(("127.0.0.1", strict_proxy.port())).await.unwrap();
        s2.write_all(b"CONNECT fake.test:8443 HTTP/1.1\r\nHost: fake.test:8443\r\n\r\n").await.unwrap();
        let mut resp2 = String::new();
        s2.read_to_string(&mut resp2).await.unwrap();
        assert!(resp2.starts_with("HTTP/1.1 403 Forbidden\r\n"), "expected 403 for remote HTTPS_PROXY, got: {resp2:?}");

        mock_task.abort();
        drop(strict_proxy);
        drop(proxy);
        crate::netauth::set_resolver_override(None);
    }

    #[tokio::test]
    async fn upstream_proxy_pins_authorized_ip_on_allow_local_false_preventing_dns_rebinding() {
        let _guard = crate::netauth::RESOLVER_TEST_LOCK.lock().await;
        crate::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
            "rebind.test".to_string(),
            vec!["93.184.216.34".parse().unwrap()],
        )])));

        // Private server on 127.0.0.1 representing an internal service reached only via DNS rebinding.
        let priv_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let priv_port = priv_listener.local_addr().unwrap().port();
        let priv_task = tokio::spawn(async move {
            while let Ok((sock, _)) = priv_listener.accept().await {
                tokio::spawn(async move {
                    let mut r = BufReader::new(sock);
                    let mut line = String::new();
                    let _ = r.read_line(&mut line).await;
                    let mut sock = r.into_inner();
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\nprivate-secret")
                        .await;
                });
            }
        });

        // Upstream proxy: if given hostname `rebind.test`, rebinds to 127.0.0.1:priv_port; if given pinned IP, refuses.
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let seen_connect = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_c = seen_connect.clone();
        let up_task = tokio::spawn(async move {
            while let Ok((sock, _)) = up_listener.accept().await {
                let seen_c = seen_c.clone();
                tokio::spawn(async move {
                    let mut r = BufReader::new(sock);
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim().to_string();
                    seen_c.lock().unwrap().push(trimmed.clone());
                    loop {
                        let mut h = String::new();
                        if r.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                            break;
                        }
                    }
                    let mut sock = r.into_inner();
                    let target = trimmed.split_whitespace().nth(1).unwrap_or("");
                    if target.starts_with("rebind.test:") {
                        if let Ok(mut priv_sock) = TcpStream::connect(("127.0.0.1", priv_port)).await {
                            let _ = sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                            let _ = tokio::io::copy_bidirectional(&mut sock, &mut priv_sock).await;
                        }
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                    }
                });
            }
        });

        let policy = {
            let lua = mlua::Lua::new();
            let t: mlua::Table = lua.load(r#"return { allow = { "rebind.test" } }"#).eval().unwrap();
            NetPolicy::from_lua(&t).unwrap()
        };
        let upstream = Upstream::fixed(&format!("http://127.0.0.1:{up_port}"), "");
        let proxy = ProxyHandle::start_with(policy, None, Some(upstream)).unwrap();

        let mut s = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
        let req = format!("GET http://rebind.test:{priv_port}/ HTTP/1.1\r\nHost: rebind.test:{priv_port}\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(
            !resp.contains("private-secret"),
            "upstream proxy must not rebind hostname to private server: {resp:?}"
        );
        assert_eq!(
            seen_connect.lock().unwrap().as_slice(),
            [format!("CONNECT 93.184.216.34:{priv_port} HTTP/1.1")],
            "upstream proxy must receive pinned IP, not hostname"
        );

        priv_task.abort();
        up_task.abort();
        drop(proxy);
        crate::netauth::set_resolver_override(None);
    }

    #[tokio::test]
    async fn local_upstream_proxy_rejects_mixed_fake_ipv4_and_ula_when_allow_local_false() {
        let _guard = crate::netauth::RESOLVER_TEST_LOCK.lock().await;
        crate::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
            "mixed-fake.test".to_string(),
            vec!["198.18.0.5".parse().unwrap(), "fd00::1".parse().unwrap()],
        )])));

        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let seen_connect = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_c = seen_connect.clone();
        let up_task = tokio::spawn(async move {
            while let Ok((sock, _)) = up_listener.accept().await {
                let seen_c = seen_c.clone();
                tokio::spawn(async move {
                    let mut r = BufReader::new(sock);
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) > 0 {
                        seen_c.lock().unwrap().push(line.trim().to_string());
                    }
                    let mut sock = r.into_inner();
                    let _ = sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                });
            }
        });

        let mut policy = {
            let lua = mlua::Lua::new();
            let t: mlua::Table = lua.load(r#"return { allow = { "mixed-fake.test" } }"#).eval().unwrap();
            NetPolicy::from_lua(&t).unwrap()
        };
        policy.fake_ip = crate::netauth::FakeIpMode::Auto;
        let upstream = Upstream::fixed(&format!("http://127.0.0.1:{up_port}"), "");
        let proxy = ProxyHandle::start_with(policy, None, Some(upstream)).unwrap();

        let mut s = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
        s.write_all(b"CONNECT mixed-fake.test:443 HTTP/1.1\r\nHost: mixed-fake.test:443\r\n\r\n").await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden\r\n"), "expected 403 Forbidden, got: {resp:?}");
        assert!(seen_connect.lock().unwrap().is_empty(), "upstream proxy must not be contacted: {:?}", seen_connect);

        up_task.abort();
        drop(proxy);
        crate::netauth::set_resolver_override(None);
    }

    #[tokio::test]
    async fn shared_connect_via_http_proxy_pinned_handles_empty_fallback_auth_ipv6_and_pipelined_bytes() {
        let err = connect_via_http_proxy_pinned("127.0.0.1:1", None, &[]).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
        let seen_c = seen.clone();
        let up_task = tokio::spawn(async move {
            while let Ok((sock, _)) = up_listener.accept().await {
                let seen_c = seen_c.clone();
                tokio::spawn(async move {
                    let mut r = BufReader::new(sock);
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut auth_hdr = None;
                    loop {
                        let mut h = String::new();
                        if r.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':')
                            && k.eq_ignore_ascii_case("proxy-authorization")
                        {
                            auth_hdr = Some(v.trim().to_string());
                        }
                    }
                    let req_line = line.trim().to_string();
                    let target = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                    seen_c.lock().unwrap().push((req_line, auth_hdr));
                    let mut sock = r.into_inner();
                    if target == "[::1]:8443" {
                        let _ = sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\npipelined-bytes").await;
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                    }
                });
            }
        });

        let addrs = vec![
            "203.0.113.10:8443".parse::<std::net::SocketAddr>().unwrap(),
            "[::1]:8443".parse::<std::net::SocketAddr>().unwrap(),
        ];
        let mut up = connect_via_http_proxy_pinned(&format!("127.0.0.1:{up_port}"), Some("Basic dXNlcjpwYXNz"), &addrs)
            .await
            .unwrap();
        let mut buf = [0u8; 15];
        up.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pipelined-bytes", "CONNECT head reader must not consume tunnel payload");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                ("CONNECT 203.0.113.10:8443 HTTP/1.1".to_string(), Some("Basic dXNlcjpwYXNz".to_string())),
                ("CONNECT [::1]:8443 HTTP/1.1".to_string(), Some("Basic dXNlcjpwYXNz".to_string())),
            ]
        );
        up_task.abort();
    }
}
