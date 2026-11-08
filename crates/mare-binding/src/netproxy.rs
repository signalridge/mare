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

use crate::netauth::normalize_host;
pub use crate::netauth::{NetAsk, NetPolicy, is_non_public, set_approver};

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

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
    let addrs = match policy.authorize(&host, port).await {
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
    let addrs = match policy.authorize(&host, port).await {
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
