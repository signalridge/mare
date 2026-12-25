//! The byte stream a `mare.http.websocket` handshake runs on (Apache-2.0). It takes the route
//! `mare.http.request` takes for the same URL: the connection's own `proxy` (`NO_PROXY` still
//! applies), else `HTTP(S)_PROXY` / `ALL_PROXY` / `NO_PROXY`, resolved by the same matcher reqwest
//! uses (`ws://` is routed as `http://`, `wss://` as `https://`). Through a proxy the stream is a
//! `CONNECT` tunnel, with TLS to the proxy first when its URL is `https://`; the target's own TLS
//! and the WebSocket handshake then run inside the tunnel. SOCKS and PAC are a clear error, and a
//! proxy failure never falls back to a direct connection.

use std::sync::Arc;

use mare_shared::redact::redact_str;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub(crate) type DialIo = Box<dyn Io>;

/// The TLS config for an `https://` proxy, built only when one is used.
pub(crate) type ProxyTls<'a> = &'a dyn Fn() -> Result<Arc<rustls::ClientConfig>, String>;

pub(crate) fn filter_ws_addrs(
    host: &str,
    addrs: Vec<std::net::SocketAddr>,
    offline: bool,
) -> Result<Vec<std::net::SocketAddr>, String> {
    if !offline {
        return Ok(addrs);
    }
    let loopback: Vec<std::net::SocketAddr> = addrs.into_iter().filter(|sa| sa.ip().is_loopback()).collect();
    if loopback.is_empty() {
        return Err(format!("offline test guard: {host} resolved to no loopback address; tests stay off the network"));
    }
    Ok(loopback)
}

/// Open the stream for `target` (a `ws://` / `wss://` URL whose host and port are `host:port`).
pub(crate) async fn dial(
    target: &url::Url,
    host: &str,
    port: u16,
    explicit_proxy: Option<&str>,
    proxy_tls: ProxyTls<'_>,
) -> Result<DialIo, String> {
    match route(target, explicit_proxy)? {
        None => direct(host, port).await,
        Some(rp) => via_proxy(&rp, host, port, proxy_tls).await,
    }
}

fn route(target: &url::Url, explicit_proxy: Option<&str>) -> Result<Option<crate::http::ResolvedProxy>, String> {
    if explicit_proxy.is_none() {
        crate::proxyenv::check_url(target.as_str()).map_err(|e| format!("websocket: {e}"))?;
    }
    let mut as_http = target.clone();
    let scheme = if target.scheme() == "wss" { "https" } else { "http" };
    as_http.set_scheme(scheme).map_err(|()| format!("websocket: cannot route a {} URL", target.scheme()))?;
    crate::http::resolve_proxy_for_url(&as_http, explicit_proxy).map_err(|e| format!("websocket: {e}"))
}

async fn direct(host: &str, port: u16) -> Result<DialIo, String> {
    let raw_addrs: Vec<std::net::SocketAddr> =
        tokio::net::lookup_host((host, port)).await.map_err(|e| redact_str(&format!("websocket: {e}")))?.collect();
    let addrs = filter_ws_addrs(host, raw_addrs, crate::http::offline_guard_active())?;
    let tcp = TcpStream::connect(&addrs[..]).await.map_err(|e| redact_str(&format!("websocket: {e}")))?;
    let _ = tcp.set_nodelay(true);
    Ok(Box::new(tcp))
}

/// The error wording avoids `HTTP <status>`, which the caller reads as the server's own answer to
/// the handshake: a proxy refusal reads `... refused CONNECT host:port: HTTP/1.1 407 ...`.
async fn via_proxy(
    rp: &crate::http::ResolvedProxy,
    host: &str,
    port: u16,
    proxy_tls: ProxyTls<'_>,
) -> Result<DialIo, String> {
    crate::http::check_offline_proxy(&rp.url)?;
    let at = rp.connect_addr();
    let fail = |e: &dyn std::fmt::Display| redact_str(&format!("websocket: proxy {at}: {e}"));
    // resolved and loopback-filtered as in `direct`: under the offline guard the name check above
    // alone would let a `*.localhost` proxy name that resolves off the machine through
    let raw_addrs: Vec<std::net::SocketAddr> =
        tokio::net::lookup_host(at.as_str()).await.map_err(|e| fail(&e))?.collect();
    let addrs = filter_ws_addrs(&rp.host, raw_addrs, crate::http::offline_guard_active())?;
    let tcp = TcpStream::connect(&addrs[..]).await.map_err(|e| fail(&e))?;
    let _ = tcp.set_nodelay(true);
    let mut io: DialIo = if rp.scheme == "https" {
        let name = rustls::pki_types::ServerName::try_from(rp.host.trim_matches(['[', ']']).to_string())
            .map_err(|e| fail(&e))?;
        let mut cfg = (*proxy_tls()?).clone();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Box::new(tokio_rustls::TlsConnector::from(Arc::new(cfg)).connect(name, tcp).await.map_err(|e| fail(&e))?)
    } else {
        Box::new(tcp)
    };
    crate::netproxy::http_connect_handshake(&mut io, rp.basic_auth.as_deref(), host, port)
        .await
        .map_err(|e| fail(&e))?;
    Ok(io)
}

#[cfg(test)]
#[path = "ws_dial_tests.rs"]
mod tests;
