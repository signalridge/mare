//! Per-process domain-filtering proxy for sandboxed commands (SPEC §5.9). Host policy, wildcard
//! and non-public-address rules adapted from Codex `codex-rs/network-proxy` (`policy.rs`,
//! Apache-2.0 — see THIRD_PARTY_NOTICES.md).
//!
//! One loopback port speaks both HTTP proxy (CONNECT + absolute-form requests) and SOCKS5
//! (sniffed by the first byte). The seatbelt profile lets the sandboxed process connect only to
//! this port; `HTTP(S)_PROXY`/`ALL_PROXY` point there. Every refusal is recorded so the caller
//! can report a structured `sandbox_denied = "network"` with the host.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use mlua::{Lua, Table};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// A sandboxed process wants a host that the allow list doesn't cover: ask whoever approves
/// network access (SPEC §5.9 network approval, Codex `network_approval.rs`). The host installs
/// the receiving end ([`set_approver`]) and answers `true` (allowed) / `false`.
pub struct NetAsk {
    pub host: String,
    pub port: u16,
    pub reply: tokio::sync::oneshot::Sender<bool>,
}

static APPROVER: std::sync::OnceLock<Mutex<Option<tokio::sync::mpsc::UnboundedSender<NetAsk>>>> =
    std::sync::OnceLock::new();

/// Install (or remove) the network approver. Without one, hosts outside the allow list are refused.
pub fn set_approver(tx: Option<tokio::sync::mpsc::UnboundedSender<NetAsk>>) {
    *APPROVER.get_or_init(|| Mutex::new(None)).lock().unwrap() = tx;
}

/// Ask the approver about `host:port`; `false` when there is none or it doesn't answer.
async fn ask_approver(host: &str, port: u16) -> bool {
    let tx = APPROVER.get().and_then(|m| m.lock().unwrap().clone());
    let Some(tx) = tx else { return false };
    let (reply, rx) = tokio::sync::oneshot::channel();
    if tx.send(NetAsk { host: host.to_string(), port, reply }).is_err() {
        return false;
    }
    rx.await.unwrap_or(false)
}

#[derive(Clone, Debug, Default)]
pub struct NetPolicy {
    allow: Vec<String>,
    deny: Vec<String>,
    default_allow: bool,
    allow_local: bool,
}

fn normalize_host(h: &str) -> String {
    let h = h.trim();
    let h = h.strip_prefix('[').and_then(|x| x.split(']').next()).unwrap_or(h);
    h.trim_end_matches('.').to_ascii_lowercase()
}

/// `example.com` exact; `*.example.com` subdomains only; `**.example.com` apex + subdomains.
fn matches(pattern: &str, host: &str) -> bool {
    if let Some(d) = pattern.strip_prefix("**.") {
        host == d || host.ends_with(&format!(".{d}"))
    } else if let Some(d) = pattern.strip_prefix("*.") {
        host.ends_with(&format!(".{d}"))
    } else {
        host == pattern
    }
}

fn validate(pattern: &str) -> Result<String, String> {
    let p = normalize_host(pattern);
    let core = p.trim_start_matches("**.").trim_start_matches("*.");
    if p.is_empty() || core.is_empty() || core.contains('*') || p == "*" || p == "**" {
        return Err(format!("invalid domain pattern `{pattern}` (a bare `*` is not allowed; use `*.example.com`)"));
    }
    Ok(p)
}

pub fn is_non_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => non_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return non_public_v4(v4);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

fn non_public_v4(ip: Ipv4Addr) -> bool {
    let cidr = |base: [u8; 4], prefix: u32| {
        let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
        (u32::from(ip) & mask) == (u32::from(Ipv4Addr::from(base)) & mask)
    };
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || cidr([0, 0, 0, 0], 8)
        || cidr([100, 64, 0, 0], 10)
        || cidr([192, 0, 0, 0], 24)
        || cidr([192, 0, 2, 0], 24)
        || cidr([198, 18, 0, 0], 15)
        || cidr([198, 51, 100, 0], 24)
        || cidr([203, 0, 113, 0], 24)
        || cidr([240, 0, 0, 0], 4)
}

impl NetPolicy {
    pub fn deny_all() -> Self {
        Self::default()
    }

    pub fn is_deny_all(&self) -> bool {
        !self.default_allow && self.allow.is_empty()
    }

    pub fn from_lua(t: &Table) -> Result<Self, String> {
        let list = |k: &str| -> Result<Vec<String>, String> {
            t.get::<Option<Vec<String>>>(k)
                .map_err(|e| e.to_string())?
                .unwrap_or_default()
                .iter()
                .map(|p| validate(p))
                .collect()
        };
        let default = t.get::<Option<String>>("default").map_err(|e| e.to_string())?;
        let default_allow = match default.as_deref() {
            None | Some("deny") => false,
            Some("allow") => true,
            Some(o) => return Err(format!("default must be \"allow\" or \"deny\", got `{o}`")),
        };
        Ok(Self {
            allow: list("allow")?,
            deny: list("deny")?,
            default_allow,
            allow_local: t.get::<Option<bool>>("allow_local").map_err(|e| e.to_string())?.unwrap_or(false),
        })
    }

    pub fn to_lua(&self, lua: &Lua) -> mlua::Result<Table> {
        let t = lua.create_table()?;
        t.set("allow", self.allow.clone())?;
        t.set("deny", self.deny.clone())?;
        t.set("default", if self.default_allow { "allow" } else { "deny" })?;
        t.set("allow_local", self.allow_local)?;
        Ok(t)
    }

    /// Name-only decision (no DNS): `Err(reason)` when refused.
    pub fn check_host(&self, host: &str) -> Result<(), String> {
        let h = normalize_host(host);
        if self.deny.iter().any(|p| matches(p, &h)) {
            return Err(format!("{h} is in the network deny list"));
        }
        if let Ok(ip) = h.parse::<IpAddr>()
            && is_non_public(ip)
            && !self.allow_local
        {
            return Err(format!("{h} is a local/private address (set allow_local = true)"));
        }
        if h == "localhost" && !self.allow_local {
            return Err("localhost is blocked (set allow_local = true)".into());
        }
        if self.default_allow || self.allow.iter().any(|p| matches(p, &h)) {
            Ok(())
        } else {
            Err(format!("{h} is not in the network allow list"))
        }
    }

    /// Refused only because the allow list doesn't cover it (approvable).
    fn not_listed(&self, host: &str) -> bool {
        let h = normalize_host(host);
        let local = h == "localhost" || h.parse::<IpAddr>().is_ok_and(is_non_public);
        !self.default_allow
            && !local
            && !self.deny.iter().any(|p| matches(p, &h))
            && !self.allow.iter().any(|p| matches(p, &h))
    }

    /// Full decision for a connection: name rules, then resolved addresses (a public name that
    /// resolves to a private address is still local — DNS rebinding / SSRF).
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        if let Err(e) = self.check_host(host) {
            // only an allow-list miss can be approved; deny-listed and local hosts stay refused
            if !(self.not_listed(host) && ask_approver(&normalize_host(host), port).await) {
                return Err(e);
            }
        }
        let h = normalize_host(host);
        let addrs: Vec<SocketAddr> =
            tokio::net::lookup_host((h.as_str(), port)).await.map_err(|e| format!("resolve {h}: {e}"))?.collect();
        if !self.allow_local && addrs.iter().any(|a| is_non_public(a.ip())) {
            return Err(format!("{h} resolves to a local/private address (set allow_local = true)"));
        }
        Ok(addrs)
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
            while let Ok((sock, _)) = listener.accept().await {
                let (p, d) = (policy.clone(), d2.clone());
                tokio::spawn(async move {
                    let _ = serve(sock, p, d).await;
                });
            }
        })
        .abort_handle();
        Ok(Self { port, denied, task })
    }
}

type Denied = Arc<Mutex<Vec<(String, String)>>>;

async fn serve(sock: TcpStream, policy: Arc<NetPolicy>, denied: Denied) -> std::io::Result<()> {
    let mut first = [0u8; 1];
    if sock.peek(&mut first).await? == 0 {
        return Ok(());
    }
    if first[0] == 0x05 { socks5(sock, &policy, &denied).await } else { http(sock, &policy, &denied).await }
}

fn record(denied: &Denied, host: &str, reason: &str) {
    tracing::info!(host, reason, "sandbox proxy denied");
    denied.lock().unwrap().push((normalize_host(host), reason.to_string()));
}

async fn http(sock: TcpStream, policy: &NetPolicy, denied: &Denied) -> std::io::Result<()> {
    let mut r = BufReader::new(sock);
    let mut head = Vec::new();
    loop {
        let n = r.read_until(b'\n', &mut head).await?;
        if n == 0 || head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            break;
        }
        if head.len() > 64 * 1024 {
            return Ok(());
        }
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let req = lines.next().unwrap_or_default();
    let mut parts = req.split_whitespace();
    let (method, target, version) =
        (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or("HTTP/1.1"));
    let (host, port, rest_line) = if method.eq_ignore_ascii_case("CONNECT") {
        let (h, p) = split_host_port(target, 443);
        (h, p, None)
    } else {
        let Ok(u) = url::Url::parse(target) else {
            r.get_mut().write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await?;
            return Ok(());
        };
        let path = match u.query() {
            Some(q) => format!("{}?{q}", u.path()),
            None => u.path().to_string(),
        };
        (
            u.host_str().unwrap_or_default().to_string(),
            u.port_or_known_default().unwrap_or(80),
            Some(format!("{method} {path} {version}")),
        )
    };
    let addrs = match policy.resolve(&host, port).await {
        Ok(a) => a,
        Err(reason) => {
            record(denied, &host, &reason);
            let body = format!("blocked by mare sandbox network policy: {reason}\n");
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nx-mare-sandbox: denied\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            r.get_mut().write_all(resp.as_bytes()).await?;
            return Ok(());
        }
    };
    let mut up = TcpStream::connect(&addrs[..]).await?;
    let buffered = r.buffer().to_vec();
    let mut client = r.into_inner();
    match rest_line {
        None => client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?,
        Some(line) => {
            let mut out = line;
            out.push_str("\r\n");
            for l in lines.filter(|l| !l.is_empty()) {
                let k = l.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
                if k != "proxy-connection" && k != "proxy-authorization" {
                    out.push_str(l);
                    out.push_str("\r\n");
                }
            }
            out.push_str("\r\n");
            up.write_all(out.as_bytes()).await?;
        }
    }
    up.write_all(&buffered).await?;
    tokio::io::copy_bidirectional(&mut client, &mut up).await?;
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

async fn socks5(mut sock: TcpStream, policy: &NetPolicy, denied: &Denied) -> std::io::Result<()> {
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
    let addrs = match policy.resolve(&host, port).await {
        Ok(a) => a,
        Err(reason) => {
            record(denied, &host, &reason);
            // 0x02: connection not allowed by ruleset
            return sock.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        }
    };
    let Ok(mut up) = TcpStream::connect(&addrs[..]).await else {
        return sock.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
    };
    sock.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    tokio::io::copy_bidirectional(&mut sock, &mut up).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pol(allow: &[&str], local: bool) -> NetPolicy {
        NetPolicy {
            allow: allow.iter().map(|p| validate(p).unwrap()).collect(),
            deny: vec![validate("bad.example.com").unwrap()],
            default_allow: false,
            allow_local: local,
        }
    }

    #[test]
    fn host_rules() {
        let p = pol(&["github.com", "*.crates.io", "**.npmjs.org"], false);
        assert!(p.check_host("GitHub.com.").is_ok());
        assert!(p.check_host("api.github.com").is_err());
        assert!(p.check_host("static.crates.io").is_ok());
        assert!(p.check_host("crates.io").is_err());
        assert!(p.check_host("npmjs.org").is_ok() && p.check_host("registry.npmjs.org").is_ok());
        assert!(p.check_host("127.0.0.1").is_err() && p.check_host("localhost").is_err());
        assert!(p.check_host("10.1.2.3").is_err());
        assert!(pol(&["*.example.com"], false).check_host("bad.example.com").is_err());
        assert!(validate("*").is_err() && validate("**").is_err() && validate("*.").is_err());
        let open = NetPolicy { default_allow: true, allow_local: true, ..Default::default() };
        assert!(open.check_host("127.0.0.1").is_ok());
    }
}
