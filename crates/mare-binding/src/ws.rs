//! `mare.http.websocket`: a client WebSocket for the Responses WebSocket transport
//! (Apache-2.0): one long connection per session, text frames are JSON events,
//! pings are answered, an idle watchdog and the cancel token bound every wait, and a failed
//! handshake reports its HTTP status so the caller can fall back to HTTP.
//!
//! TLS uses the same rustls + platform verifier as `mare.http` (system roots, plus
//! `MARE_CA_CERTIFICATE` / `SSL_CERT_FILE` / `SSL_CERT_DIR`), and the connection takes the same
//! proxy route as `mare.http.request` ([`crate::ws_dial`]). Inside a tool call with a restricted
//! network the connection is refused: WebSockets don't go through the shared authorization layer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mlua::{Lua, Table, UserData, UserDataRegistry, Value};
use tokio::sync::Mutex as AsyncMutex;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;

use super::task::opt_token;
use mare_shared::lua::{reg, rt_err};
use mare_shared::redact::redact_str;

type Stream = WebSocketStream<MaybeTlsStream<crate::ws_dial::DialIo>>;

/// The rustls client config: aws-lc-rs (the provider reqwest uses) + the platform verifier,
/// with the custom CA certificates of `crate::cacerts` added.
fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    let extra = crate::cacerts::load_from_env()?;
    let cfg = crate::cacerts::rustls_client_config(extra)?;
    Ok(Arc::new(cfg))
}

fn normalize_ws_url(url: &str) -> Result<(url::Url, bool), String> {
    let parsed = url::Url::parse(url).map_err(|e| redact_str(&format!("websocket: invalid url {url}: {e}")))?;
    let is_tls = match parsed.scheme() {
        "ws" => false,
        "wss" => true,
        other => {
            return Err(redact_str(&format!(
                "websocket: unsupported url scheme `{other}` in {url} (expected ws:// or wss://)"
            )));
        }
    };
    Ok((parsed, is_tls))
}

/// Connect: the handshake's HTTP status (when the server answered) is part of the error so the
/// caller can tell "not supported" (e.g. 404/426) from a network failure.
async fn connect(
    url: &str,
    headers: Vec<(String, String)>,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
    proxy: Option<&str>,
) -> Result<Stream, String> {
    connect_with(url, headers, timeout, cancel, proxy, None).await
}

/// [`connect`] with the TLS config given (tests trust their own CA); `None` = [`tls_config`].
pub(crate) async fn connect_with(
    url: &str,
    headers: Vec<(String, String)>,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
    proxy: Option<&str>,
    tls: Option<Arc<rustls::ClientConfig>>,
) -> Result<Stream, String> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err("aborted".to_string());
    }
    let (parsed, is_tls) = normalize_ws_url(url)?;
    let normalized = parsed.as_str();
    crate::http::check_offline_url(normalized)?;
    let mut req =
        normalized.into_client_request().map_err(|e| redact_str(&format!("websocket: invalid url {url}: {e}")))?;
    for (k, v) in headers {
        let name =
            HeaderName::from_bytes(k.as_bytes()).map_err(|e| redact_str(&format!("websocket: header {k}: {e}")))?;
        let value = HeaderValue::from_str(&v).map_err(|e| redact_str(&format!("websocket: header {k}: {e}")))?;
        req.headers_mut().insert(name, value);
    }
    let host = req
        .uri()
        .host()
        .ok_or_else(|| redact_str(&format!("websocket: missing host in {url}")))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = req.uri().port_u16().unwrap_or(if is_tls { 443 } else { 80 });
    let tls_for = || tls.clone().map_or_else(tls_config, Ok);
    let connector = if is_tls { Some(Connector::Rustls(tls_for()?)) } else { None };
    let fut = async {
        let io = crate::ws_dial::dial(&parsed, &host, port, proxy, &tls_for).await?;
        match tokio_tungstenite::client_async_tls_with_config(req, io, None, connector).await {
            Err(WsError::Http(resp)) => Err(format!("websocket: HTTP {} during the handshake", resp.status().as_u16())),
            Err(e) => Err(redact_str(&format!("websocket: {e}"))),
            Ok((s, _resp)) => Ok(s),
        }
    };
    tokio::select! {
        biased;
        _ = mare_shared::cancel::cancel_or_pending(cancel) => Err("aborted".to_string()),
        _ = tokio::time::sleep(timeout.min(Duration::from_millis(MAX_TIMEOUT_MS))) => Err(format!("websocket: connect timed out after {} ms", timeout.as_millis())),
        res = fut => res,
    }
}

static PING_SEQ: AtomicU64 = AtomicU64::new(1);
const DEFAULT_PING_TIMEOUT_MS: u64 = 1_500;
const DEFAULT_CLOSE_TIMEOUT_MS: u64 = 1_500;
const MAX_TIMEOUT_MS: u64 = 30 * 24 * 60 * 60 * 1_000;

fn parse_timeout_ms(opts: &Option<Table>, field: &str) -> Option<Duration> {
    opts.as_ref()
        .and_then(|o| o.get::<Option<f64>>(field).ok().flatten())
        .filter(|ms| ms.is_finite() && *ms >= 0.0)
        .map(|ms| Duration::from_millis(ms.min(MAX_TIMEOUT_MS as f64) as u64))
}

fn deadline_after(d: Duration) -> tokio::time::Instant {
    let clamped = d.min(Duration::from_millis(MAX_TIMEOUT_MS));
    tokio::time::Instant::now()
        .checked_add(clamped)
        .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundErr {
    Cancelled,
    Closed,
    TimedOut,
}

async fn await_bounded<F, T>(
    fut: F,
    tok: Option<&CancellationToken>,
    close_tok: &CancellationToken,
    deadline: Option<tokio::time::Instant>,
) -> Result<T, BoundErr>
where
    F: std::future::Future<Output = T>,
{
    tokio::select! {
        biased;
        _ = mare_shared::cancel::cancel_or_pending(tok) => Err(BoundErr::Cancelled),
        _ = close_tok.cancelled() => Err(BoundErr::Closed),
        _ = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending().await,
            }
        } => Err(BoundErr::TimedOut),
        v = fut => Ok(v),
    }
}

/// One connection; methods serialize on the inner lock (one request stream at a time).
pub struct Ws {
    inner: Arc<AsyncMutex<Option<Stream>>>,
    closed: Arc<AtomicBool>,
    close_token: CancellationToken,
}

impl Ws {
    fn from_stream(s: Stream) -> Self {
        Self {
            inner: Arc::new(AsyncMutex::new(Some(s))),
            closed: Arc::new(AtomicBool::new(false)),
            close_token: CancellationToken::new(),
        }
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
        self.close_token.cancel();
    }

    fn clear_stream(&self, g: &mut Option<Stream>) {
        *g = None;
        self.mark_closed();
    }
}

impl UserData for Ws {
    fn register(m: &mut UserDataRegistry<Self>) {
        // send(text, opts?): one text frame with optional { timeout_ms?, cancel? }.
        reg::async_method(m, "mare.WebSocket", "send", |lua, this, (text, opts): (String, Option<Table>)| async move {
            crate::exec_gate::check_unpoisoned(&lua)?;
            let tok: Option<CancellationToken> = opt_token(&opts);
            let deadline = parse_timeout_ms(&opts, "timeout_ms").map(deadline_after);
            if tok.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(rt_err("aborted"));
            }
            if this.closed.load(Ordering::Acquire) {
                return Err(rt_err("transport: websocket is closed"));
            }
            let mut g = match await_bounded(this.inner.lock(), tok.as_ref(), &this.close_token, deadline).await {
                Ok(g) => g,
                Err(BoundErr::Cancelled) => return Err(rt_err("aborted")),
                Err(BoundErr::Closed) => return Err(rt_err("transport: websocket is closed")),
                Err(BoundErr::TimedOut) => {
                    this.mark_closed();
                    return Err(rt_err("transport: websocket send timed out"));
                }
            };
            let Some(s) = g.as_mut() else {
                this.mark_closed();
                return Err(rt_err("transport: websocket is closed"));
            };
            crate::exec_gate::check_unpoisoned(&lua)?;
            match await_bounded(s.send(Message::Text(text.into())), tok.as_ref(), &this.close_token, deadline).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => {
                    this.clear_stream(&mut g);
                    Err(rt_err(redact_str(&format!("transport: websocket send: {e}"))))
                }
                Err(BoundErr::Cancelled) => {
                    this.clear_stream(&mut g);
                    Err(rt_err("aborted"))
                }
                Err(BoundErr::Closed) => {
                    this.clear_stream(&mut g);
                    Err(rt_err("transport: websocket is closed"))
                }
                Err(BoundErr::TimedOut) => {
                    this.clear_stream(&mut g);
                    Err(rt_err("transport: websocket send timed out"))
                }
            }
        });
        // recv({idle_ms?, cancel?}) -> text | nil, reason: the next text frame. Pings are
        // answered; unexpected binary frames close the connection and raise `malformed_response:`;
        // a close frame or EOF returns nil + reason (the connection is gone); the idle
        // watchdog raises a retryable `transport:` error, a cancel raises "aborted".
        reg::async_method(m, "mare.WebSocket", "recv", |_, this, opts: Option<Table>| async move {
            let idle = parse_timeout_ms(&opts, "idle_ms");
            let tok: Option<CancellationToken> = opt_token(&opts);
            if tok.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(rt_err("aborted"));
            }
            if this.closed.load(Ordering::Acquire) {
                return Ok((None, Some("websocket is closed".to_string())));
            }
            let lock_deadline = idle.map(deadline_after);
            let mut g = match await_bounded(this.inner.lock(), tok.as_ref(), &this.close_token, lock_deadline).await {
                Ok(g) => g,
                Err(BoundErr::Cancelled) => return Err(rt_err("aborted")),
                Err(BoundErr::Closed) => return Ok((None, Some("websocket is closed".to_string()))),
                Err(BoundErr::TimedOut) => {
                    this.mark_closed();
                    return Err(rt_err("transport: idle timeout waiting for websocket"));
                }
            };
            loop {
                let Some(s) = g.as_mut() else {
                    this.mark_closed();
                    return Ok((None, Some("websocket is closed".to_string())));
                };
                let frame_deadline = idle.map(deadline_after);
                let msg = match await_bounded(s.next(), tok.as_ref(), &this.close_token, frame_deadline).await {
                    Ok(m) => m,
                    Err(BoundErr::Cancelled) => return Err(rt_err("aborted")),
                    Err(BoundErr::Closed) => {
                        this.clear_stream(&mut g);
                        return Ok((None, Some("websocket is closed".to_string())));
                    }
                    Err(BoundErr::TimedOut) => {
                        this.clear_stream(&mut g);
                        return Err(rt_err("transport: idle timeout waiting for websocket"));
                    }
                };
                match msg {
                    Some(Ok(Message::Text(t))) => return Ok((Some(t.to_string()), None)),
                    Some(Ok(Message::Binary(_))) => {
                        this.clear_stream(&mut g);
                        return Err(rt_err("malformed_response: unexpected binary websocket frame"));
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let Some(s) = g.as_mut() else {
                            this.mark_closed();
                            return Ok((None, Some("websocket is closed".to_string())));
                        };
                        match await_bounded(s.send(Message::Pong(p)), tok.as_ref(), &this.close_token, frame_deadline)
                            .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                this.clear_stream(&mut g);
                                return Err(rt_err(redact_str(&format!("transport: websocket pong: {e}"))));
                            }
                            Err(BoundErr::Cancelled) => {
                                this.clear_stream(&mut g);
                                return Err(rt_err("aborted"));
                            }
                            Err(BoundErr::Closed) => {
                                this.clear_stream(&mut g);
                                return Ok((None, Some("websocket is closed".to_string())));
                            }
                            Err(BoundErr::TimedOut) => {
                                this.clear_stream(&mut g);
                                return Err(rt_err("transport: idle timeout waiting for websocket"));
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        this.clear_stream(&mut g);
                        let why = frame
                            .map(|f| redact_str(&format!("closed ({}: {})", u16::from(f.code), f.reason)))
                            .unwrap_or_else(|| "closed".to_string());
                        return Ok((None, Some(why)));
                    }
                    Some(Err(e)) => {
                        this.clear_stream(&mut g);
                        return Err(rt_err(redact_str(&format!("transport: websocket: {e}"))));
                    }
                    None => {
                        this.clear_stream(&mut g);
                        return Ok((None, Some("closed".to_string())));
                    }
                }
            }
        });
        // ping({timeout_ms?, cancel?}) -> alive, reason: bounded liveness probe using a
        // payload-correlated WebSocket Ping/Pong. Raises "aborted" on cancel; returns (false, why)
        // and closes the connection on timeout, close, unexpected frame, or I/O error.
        reg::async_method(m, "mare.WebSocket", "ping", |lua, this, opts: Option<Table>| async move {
            crate::exec_gate::check_unpoisoned(&lua)?;
            let timeout =
                parse_timeout_ms(&opts, "timeout_ms").unwrap_or_else(|| Duration::from_millis(DEFAULT_PING_TIMEOUT_MS));
            let tok: Option<CancellationToken> = opt_token(&opts);
            if tok.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(rt_err("aborted"));
            }
            if this.closed.load(Ordering::Acquire) {
                return Ok((false, Some("websocket is closed".to_string())));
            }
            let deadline = deadline_after(timeout);
            let mut g = match await_bounded(this.inner.lock(), tok.as_ref(), &this.close_token, Some(deadline)).await {
                Ok(g) => g,
                Err(BoundErr::Cancelled) => return Err(rt_err("aborted")),
                Err(BoundErr::Closed) => return Ok((false, Some("websocket is closed".to_string()))),
                Err(BoundErr::TimedOut) => {
                    this.mark_closed();
                    return Ok((false, Some(format!("ping timed out after {} ms", timeout.as_millis()))));
                }
            };
            let Some(s) = g.as_mut() else {
                this.mark_closed();
                return Ok((false, Some("websocket is closed".to_string())));
            };
            crate::exec_gate::check_unpoisoned(&lua)?;
            let payload = format!("mare-ping-{}", PING_SEQ.fetch_add(1, Ordering::Relaxed)).into_bytes();
            let send_res = match await_bounded(
                s.send(Message::Ping(payload.clone().into())),
                tok.as_ref(),
                &this.close_token,
                Some(deadline),
            )
            .await
            {
                Ok(r) => r,
                Err(BoundErr::Cancelled) => {
                    this.clear_stream(&mut g);
                    return Err(rt_err("aborted"));
                }
                Err(BoundErr::Closed) => {
                    this.clear_stream(&mut g);
                    return Ok((false, Some("websocket is closed".to_string())));
                }
                Err(BoundErr::TimedOut) => {
                    this.clear_stream(&mut g);
                    return Ok((false, Some(format!("ping timed out after {} ms", timeout.as_millis()))));
                }
            };
            if let Err(e) = send_res {
                this.clear_stream(&mut g);
                return Ok((false, Some(redact_str(&format!("ping send: {e}")))));
            }
            loop {
                let msg = match await_bounded(s.next(), tok.as_ref(), &this.close_token, Some(deadline)).await {
                    Ok(m) => m,
                    Err(BoundErr::Cancelled) => {
                        this.clear_stream(&mut g);
                        return Err(rt_err("aborted"));
                    }
                    Err(BoundErr::Closed) => {
                        this.clear_stream(&mut g);
                        return Ok((false, Some("websocket is closed".to_string())));
                    }
                    Err(BoundErr::TimedOut) => {
                        this.clear_stream(&mut g);
                        return Ok((false, Some(format!("pong timed out after {} ms", timeout.as_millis()))));
                    }
                };
                match msg {
                    Some(Ok(Message::Pong(p))) if p.as_ref() == payload.as_slice() => {
                        return Ok((true, None));
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Ping(p))) => {
                        match await_bounded(s.send(Message::Pong(p)), tok.as_ref(), &this.close_token, Some(deadline))
                            .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                this.clear_stream(&mut g);
                                return Ok((false, Some(redact_str(&format!("pong reply: {e}")))));
                            }
                            Err(BoundErr::Cancelled) => {
                                this.clear_stream(&mut g);
                                return Err(rt_err("aborted"));
                            }
                            Err(BoundErr::Closed) => {
                                this.clear_stream(&mut g);
                                return Ok((false, Some("websocket is closed".to_string())));
                            }
                            Err(BoundErr::TimedOut) => {
                                this.clear_stream(&mut g);
                                return Ok((
                                    false,
                                    Some(format!("pong reply timed out after {} ms", timeout.as_millis())),
                                ));
                            }
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        this.clear_stream(&mut g);
                        let why = frame
                            .map(|f| redact_str(&format!("closed ({}: {})", u16::from(f.code), f.reason)))
                            .unwrap_or_else(|| "closed".to_string());
                        return Ok((false, Some(why)));
                    }
                    Some(Ok(_)) => {
                        this.clear_stream(&mut g);
                        return Ok((false, Some("unexpected frame during ping".to_string())));
                    }
                    Some(Err(e)) => {
                        this.clear_stream(&mut g);
                        return Ok((false, Some(redact_str(&format!("ping recv: {e}")))));
                    }
                    None => {
                        this.clear_stream(&mut g);
                        return Ok((false, Some("closed".to_string())));
                    }
                }
            }
        });
        reg::async_method(m, "mare.WebSocket", "close", |_, this, opts: Option<Table>| async move {
            this.mark_closed();
            let timeout = parse_timeout_ms(&opts, "timeout_ms")
                .unwrap_or_else(|| Duration::from_millis(DEFAULT_CLOSE_TIMEOUT_MS));
            let deadline = deadline_after(timeout);
            let stream = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => None,
                mut g = this.inner.lock() => g.take(),
            };
            if let Some(mut s) = stream {
                let _ = tokio::time::timeout_at(deadline, s.close(None)).await;
            }
            Ok(())
        });
        reg::async_method(m, "mare.WebSocket", "is_closed", |_, this, ()| async move {
            Ok(this.closed.load(Ordering::Acquire) || this.inner.try_lock().is_ok_and(|g| g.is_none()))
        });
    }
}

/// `mare.http.websocket { url, headers?, timeout_ms?, cancel?, proxy? }` → connection (raises on
/// failure; the message carries `HTTP <status>` when the handshake was answered, or `"aborted"` on
/// cancel). `proxy` means what it means for `mare.http.request`.
pub fn install(lua: &Lua, http: &Table) -> mlua::Result<()> {
    reg::set_async_fn(lua, http, "mare.http", "websocket", |lua, opts: Table| {
        let barrier = crate::exec_gate::check_unpoisoned(&lua);
        let entry = (|| -> mlua::Result<String> {
            let url: String = opts.get("url")?;
            if let Some(active) = crate::exec_ctx::active(&lua)? {
                if !matches!(&active.policy.network, crate::ossandbox::Network::Open) {
                    let host = url::Url::parse(&url)
                        .ok()
                        .and_then(|u| u.host_str().map(|h| h.trim_matches(['[', ']']).to_owned()))
                        .unwrap_or_else(|| "invalid WebSocket URL".to_string());
                    return Err(crate::exec_ctx::deny_network(&lua, &active, &host, "WebSockets need an open network"));
                }
                crate::exec_ctx::check_with(&lua, &active, "network", &url)?;
            }
            Ok(url)
        })();
        async move {
            barrier?;
            let url = entry?;
            let timeout = match opts.get::<Value>("timeout_ms")? {
                Value::Nil => Duration::from_millis(15_000),
                Value::Integer(n) if n >= 0 => Duration::from_millis((n as u64).min(MAX_TIMEOUT_MS)),
                Value::Number(ms) if ms.is_finite() && ms >= 0.0 => {
                    Duration::from_millis(ms.min(MAX_TIMEOUT_MS as f64) as u64)
                }
                _ => return Err(rt_err("websocket: timeout_ms must be a non-negative finite number")),
            };
            let tok: Option<CancellationToken> = opt_token(&Some(opts.clone()));
            let proxy = crate::http::explicit_proxy_opt(&opts)?;
            let mut headers = vec![("user-agent".to_string(), concat!("mare/", env!("CARGO_PKG_VERSION")).to_string())];
            if let Some(h) = opts.get::<Option<Table>>("headers")? {
                for pair in h.pairs::<String, Value>() {
                    let (k, v) = pair?;
                    if let Value::String(s) = v {
                        headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&k));
                        headers.push((k, s.to_str()?.to_string()));
                    }
                }
            }
            crate::exec_gate::check_unpoisoned(&lua)?;
            let s = connect(&url, headers, timeout, tok.as_ref(), proxy.as_deref())
                .await
                .map_err(|e| rt_err(redact_str(&e)))?;
            Ok(Ws::from_stream(s))
        }
    })
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use futures_util::{SinkExt, StreamExt};
    use mlua::ObjectLike;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    #[tokio::test]
    async fn ws_connect_enforces_offline_guard_and_allows_loopback() {
        // Non-loopback hostnames and literal IPs must be rejected.
        for bad in ["ws://example.com:8080/ws", "ws://1.1.1.1:8080/ws", "wss://[2001:db8::1]:8080/ws"] {
            let err = connect(bad, vec![], Duration::from_secs(2), None, None).await.err().expect("connect must fail");
            assert!(err.contains("offline test guard"), "expected offline guard for {bad}, got: {err}");
        }

        // Resolved non-loopback IP (e.g. poisoned *.localhost) must be rejected.
        let public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 8080);
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let err = crate::ws_dial::filter_ws_addrs("evil.localhost", vec![public], true).unwrap_err();
        assert!(err.contains("offline test guard"), "expected offline guard for non-loopback resolution, got: {err}");
        assert_eq!(
            crate::ws_dial::filter_ws_addrs("evil.localhost", vec![public, loopback], true).unwrap(),
            vec![loopback]
        );

        // Positive loopback case: real loopback WebSocket handshake succeeds.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            if let Some(Ok(msg)) = ws.next().await {
                let _ = ws.send(msg).await;
            }
        });
        let mut client =
            connect(&format!("ws://127.0.0.1:{port}/"), vec![], Duration::from_secs(2), None, None).await.unwrap();
        client.send(Message::Text("ping".into())).await.unwrap();
        let reply = client.next().await.unwrap().unwrap();
        assert_eq!(reply.into_text().unwrap(), "ping");
        srv.abort();
    }

    #[tokio::test]
    async fn ws_ping_correlates_pong_handles_server_ping_and_detects_dead_and_cancelled() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                let http = lua.create_table().unwrap();
                crate::task::install(&lua, &mare).unwrap();
                install(&lua, &http).unwrap();
                mare.set("http", http).unwrap();
                lua.globals().set("mare", mare).unwrap();

                // Server 1: sends stale Pong + server Ping before answering client Ping with matching Pong.
                let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let p1 = l1.local_addr().unwrap().port();
                let s1 = tokio::spawn(async move {
                    let (tcp, _) = l1.accept().await.unwrap();
                    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    if let Some(Ok(Message::Ping(payload))) = ws.next().await {
                        ws.send(Message::Pong(b"stale-pong".to_vec().into())).await.unwrap();
                        ws.send(Message::Ping(b"srv-ping".to_vec().into())).await.unwrap();
                        let srv_pong = ws.next().await.unwrap().unwrap();
                        assert_eq!(srv_pong, Message::Pong(b"srv-ping".to_vec().into()));
                        ws.send(Message::Pong(payload)).await.unwrap();
                    }
                    // Second ping: server sends an unexpected text frame -> must fail and close.
                    if let Some(Ok(Message::Ping(_))) = ws.next().await {
                        ws.send(Message::Text("trailing-stale-frame".into())).await.unwrap();
                    }
                });

                let (alive1, reason1, alive2, reason2, closed2): (bool, Option<String>, bool, Option<String>, bool) =
                    lua.load(format!(
                        r#"
                        local c = mare.http.websocket({{ url = "ws://127.0.0.1:{p1}/" }})
                        local a1, r1 = c:ping({{ timeout_ms = 1000 }})
                        local a2, r2 = c:ping({{ timeout_ms = 1000 }})
                        return a1, r1, a2, r2, c:is_closed()
                        "#
                    ))
                    .eval_async()
                    .await
                    .unwrap();
                assert!(alive1 && reason1.is_none(), "correlated pong must succeed: alive={alive1} reason={reason1:?}");
                assert!(!alive2 && closed2, "unexpected frame must fail and close: alive={alive2} closed={closed2}");
                assert!(reason2.as_deref().unwrap_or("").contains("unexpected frame"), "{reason2:?}");
                s1.abort();

                // Server 2: blackholes socket after handshake (no Pong, no Close) -> times out cleanly.
                let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let p2 = l2.local_addr().unwrap().port();
                let s2 = tokio::spawn(async move {
                    while let Ok((tcp, _)) = l2.accept().await {
                        tokio::spawn(async move {
                            let Ok(_ws) = tokio_tungstenite::accept_async(tcp).await else { return };
                            std::future::pending::<()>().await;
                        });
                    }
                });

                let (alive_dead, reason_dead, closed_dead): (bool, Option<String>, bool) = lua
                    .load(format!(
                        r#"
                        local c = mare.http.websocket({{ url = "ws://127.0.0.1:{p2}/" }})
                        local ok, why = c:ping({{ timeout_ms = 80 }})
                        return ok, why, c:is_closed()
                        "#
                    ))
                    .eval_async()
                    .await
                    .unwrap();
                assert!(!alive_dead && closed_dead, "blackholed socket must time out and close");
                assert!(reason_dead.as_deref().unwrap_or("").contains("timed out"), "{reason_dead:?}");

                // Server 2 again: cancellation aborts promptly before timeout.
                let (pcall_ok, err_str, closed_cancel): (bool, String, bool) = lua
                    .load(format!(
                        r#"
                        local c = mare.http.websocket({{ url = "ws://127.0.0.1:{p2}/" }})
                        local tok = mare.task.token()
                        local t = mare.task.spawn(function()
                            mare.task.sleep(30)
                            tok:cancel()
                        end)
                        local ok, err = pcall(c.ping, c, {{ timeout_ms = 5000, cancel = tok }})
                        t:wait()
                        return ok, tostring(err), c:is_closed()
                        "#
                    ))
                    .eval_async()
                    .await
                    .unwrap();
                assert!(
                    !pcall_ok && err_str.contains("aborted"),
                    "cancel must raise aborted: ok={pcall_ok} err={err_str}"
                );
                assert!(closed_cancel, "cancelled mid-ping must drop socket");
                s2.abort();
            })
            .await;
    }

    #[tokio::test]
    async fn ws_connect_honors_cancel_token() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                let http = lua.create_table().unwrap();
                crate::task::install(&lua, &mare).unwrap();
                install(&lua, &http).unwrap();
                mare.set("http", http).unwrap();
                lua.globals().set("mare", mare).unwrap();

                // Listener accepts TCP connection and never responds to HTTP upgrade (stalled handshake).
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = l.local_addr().unwrap().port();
                let srv = tokio::spawn(async move {
                    let mut held = Vec::new();
                    while let Ok((tcp, _)) = l.accept().await {
                        held.push(tcp);
                    }
                });

                let started = std::time::Instant::now();
                let (ok1, err1, ok2, err2): (bool, String, bool, String) = lua
                    .load(format!(
                        r#"
                        local tok1 = mare.task.token()
                        tok1:cancel()
                        local ok1, err1 = pcall(mare.http.websocket, {{
                            url = "ws://127.0.0.1:{port}/",
                            timeout_ms = 5000,
                            cancel = tok1,
                        }})

                        local tok2 = mare.task.token()
                        local t = mare.task.spawn(function()
                            mare.task.sleep(30)
                            tok2:cancel()
                        end)
                        local ok2, err2 = pcall(mare.http.websocket, {{
                            url = "ws://127.0.0.1:{port}/",
                            timeout_ms = 5000,
                            cancel = tok2,
                        }})
                        t:wait()
                        return ok1, tostring(err1), ok2, tostring(err2)
                        "#
                    ))
                    .eval_async()
                    .await
                    .unwrap();
                let elapsed = started.elapsed();
                assert!(!ok1 && err1.contains("aborted"), "pre-cancelled connect must abort immediately: ok={ok1} err={err1}");
                assert!(!ok2 && err2.contains("aborted"), "mid-handshake cancel must abort: ok={ok2} err={err2}");
                assert!(
                    elapsed < Duration::from_millis(1500),
                    "cancelled ws connect must return promptly instead of waiting for timeout_ms=5000 (elapsed={elapsed:?})"
                );
                srv.abort();
            })
            .await;
    }

    #[tokio::test]
    async fn ws_normalizes_uppercase_schemes_and_rejects_binary_frames() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let srv = tokio::spawn(async move {
                    // Connection 1: uppercase WS:// echo
                    let (tcp, _) = listener.accept().await.unwrap();
                    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    if let Some(Ok(msg)) = ws.next().await {
                        let _ = ws.send(msg).await;
                    }
                    // Connection 2: server sends unexpected Binary frame
                    let (tcp2, _) = listener.accept().await.unwrap();
                    let mut ws2 = tokio_tungstenite::accept_async(tcp2).await.unwrap();
                    let _ = ws2.send(Message::Binary(vec![0xff, 0x00, 0x61].into())).await;
                });

                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                let http = lua.create_table().unwrap();
                crate::task::install(&lua, &mare).unwrap();
                install(&lua, &http).unwrap();
                mare.set("http", http).unwrap();
                lua.globals().set("mare", mare).unwrap();

                // Uppercase WS:// and WSS:// normalize consistently; non-ws schemes are rejected.
                let (wss_url, wss_tls) = normalize_ws_url("WSS://127.0.0.1/chat").unwrap();
                assert!(wss_tls && wss_url.scheme() == "wss");
                let (ws_url, ws_tls) = normalize_ws_url("Ws://127.0.0.1/chat").unwrap();
                assert!(!ws_tls && ws_url.scheme() == "ws");
                let bad_scheme = connect("http://127.0.0.1:80/", vec![], Duration::from_secs(2), None, None)
                    .await
                    .err()
                    .expect("connect must fail");
                assert!(bad_scheme.contains("scheme"), "{bad_scheme}");

                let (echo, bin_ok, bin_err, closed_after_bin): (Option<String>, bool, String, bool) = lua
                    .load(format!(
                        r#"
                        local c1 = mare.http.websocket({{ url = "WS://127.0.0.1:{port}/" }})
                        c1:send("hello")
                        local echo = c1:recv({{ idle_ms = 1000 }})
                        c1:close()

                        local c2 = mare.http.websocket({{ url = "ws://127.0.0.1:{port}/" }})
                        local ok, err = pcall(c2.recv, c2, {{ idle_ms = 1000 }})
                        return echo, ok, tostring(err), c2:is_closed()
                        "#
                    ))
                    .eval_async()
                    .await
                    .unwrap();

                assert_eq!(echo.as_deref(), Some("hello"));
                assert!(!bin_ok, "binary frame must be rejected per text-frame contract");
                assert!(bin_err.contains("malformed_response:"), "expected malformed_response error, got: {bin_err}");
                assert!(closed_after_bin, "connection must close after unexpected binary frame");
                srv.abort();
            })
            .await;
    }

    #[tokio::test]
    async fn ws_ping_bounds_lock_wait_and_cancel_and_close_is_bounded() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let srv = tokio::spawn(async move {
                    let mut sockets = Vec::new();
                    while let Ok((tcp, _)) = listener.accept().await {
                        if let Ok(ws) = tokio_tungstenite::accept_async(tcp).await {
                            sockets.push(ws);
                        }
                    }
                    std::future::pending::<()>().await;
                });

                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                let http = lua.create_table().unwrap();
                crate::task::install(&lua, &mare).unwrap();
                install(&lua, &http).unwrap();
                mare.set("http", http).unwrap();
                lua.globals().set("mare", mare).unwrap();

                let started = tokio::time::Instant::now();
                let (alive, why, closed_after_ping, tok_ok, tok_err, send_ok, send_err): (
                    bool,
                    Option<String>,
                    bool,
                    bool,
                    String,
                    bool,
                    String,
                ) = lua
                    .load(format!(
                        r#"
                        -- 1) ping timeout bounds lock contention on Ws.inner
                        local c1 = mare.http.websocket({{ url = "ws://127.0.0.1:{port}/" }})
                        local reader = mare.task.spawn(function()
                            return pcall(c1.recv, c1, {{ idle_ms = 5000 }})
                        end)
                        mare.task.sleep(20)
                        local alive, why = c1:ping({{ timeout_ms = 60 }})
                        local closed_after_ping = c1:is_closed()
                        reader:wait()

                        -- 2) cancel interrupts ping and send while another task holds Ws.inner
                        local c2 = mare.http.websocket({{ url = "ws://127.0.0.1:{port}/" }})
                        local reader2 = mare.task.spawn(function()
                            return pcall(c2.recv, c2, {{ idle_ms = 5000 }})
                        end)
                        local tok = mare.task.token()
                        local canceller = mare.task.spawn(function()
                            mare.task.sleep(30)
                            tok:cancel()
                        end)
                        local pok, perr = pcall(c2.ping, c2, {{ timeout_ms = 5000, cancel = tok }})
                        local sok, serr = pcall(c2.send, c2, "hello", {{ timeout_ms = 5000, cancel = tok }})
                        canceller:wait()
                        c2:close({{ timeout_ms = 40 }})
                        reader2:wait()
                        return alive, why, closed_after_ping, pok, tostring(perr), sok, tostring(serr)
                        "#
                    ))
                    .eval_async()
                    .await
                    .unwrap();
                let elapsed = started.elapsed();

                assert!(!alive, "ping under contended lock must time out");
                assert!(why.as_deref().is_some_and(|w| w.contains("timed out")), "unexpected ping reason: {why:?}");
                assert!(closed_after_ping, "timed-out ping must close the connection");
                assert!(!tok_ok && tok_err.contains("aborted"), "cancelled ping must abort: ok={tok_ok} err={tok_err}");
                assert!(
                    !send_ok && send_err.contains("aborted"),
                    "cancelled send must abort: ok={send_ok} err={send_err}"
                );
                assert!(elapsed < Duration::from_secs(2), "ping/send/close should stay tightly bounded: {elapsed:?}");

                // 3) close({ timeout_ms }) never blocks indefinitely when inner mutex is externally held.
                let s = connect(&format!("ws://127.0.0.1:{port}/"), vec![], Duration::from_secs(2), None, None)
                    .await
                    .unwrap();
                let ws = Ws::from_stream(s);
                let hold = ws.inner.clone();
                let _held = hold.lock().await;
                let ud = lua.create_userdata(ws).unwrap();
                let close_started = tokio::time::Instant::now();
                let close_fn: mlua::Function = ud.get("close").unwrap();
                let opts = lua.create_table().unwrap();
                opts.set("timeout_ms", 40).unwrap();
                close_fn.call_async::<()>((&ud, opts)).await.unwrap();
                let close_elapsed = close_started.elapsed();
                assert!(close_elapsed < Duration::from_secs(2), "close must stay bounded: {close_elapsed:?}");
                let is_closed_fn: mlua::Function = ud.get("is_closed").unwrap();
                assert!(is_closed_fn.call_async::<bool>(&ud).await.unwrap());

                srv.abort();
            })
            .await;
    }

    #[tokio::test]
    async fn ws_clamps_extreme_timeouts_without_panicking() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let srv = tokio::spawn(async move {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    while let Some(Ok(msg)) = ws.next().await {
                        if matches!(msg, Message::Text(_)) {
                            let _ = ws.send(msg).await;
                        }
                    }
                });

                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                let http = lua.create_table().unwrap();
                crate::task::install(&lua, &mare).unwrap();
                install(&lua, &http).unwrap();
                mare.set("http", http).unwrap();
                lua.globals().set("mare", mare).unwrap();

                let (echo, alive, recv_ok, recv_err, bad_ok, bad_err): (
                    Option<String>,
                    bool,
                    bool,
                    String,
                    bool,
                    String,
                ) = lua
                    .load(format!(
                        r#"
                        local bad_ok, bad_err = pcall(mare.http.websocket, {{ url = "ws://127.0.0.1:{port}/", timeout_ms = "bad" }})
                        local c = mare.http.websocket({{ url = "ws://127.0.0.1:{port}/", timeout_ms = 1e20 }})
                        c:send("hi", {{ timeout_ms = 1e20 }})
                        local echo = c:recv({{ idle_ms = 1e20 }})
                        local alive = c:ping({{ timeout_ms = 1e20 }})
                        local tok = mare.task.token()
                        local t = mare.task.spawn(function()
                            mare.task.sleep(20)
                            tok:cancel()
                        end)
                        local recv_ok, recv_err = pcall(c.recv, c, {{ idle_ms = 1e20, cancel = tok }})
                        t:wait()
                        c:close({{ timeout_ms = 1e20 }})
                        return echo, alive, recv_ok, tostring(recv_err), bad_ok, tostring(bad_err)
                        "#
                    ))
                    .eval_async()
                    .await
                    .unwrap();

                assert_eq!(echo.as_deref(), Some("hi"));
                assert!(alive);
                assert!(!recv_ok && recv_err.contains("aborted"), "expected aborted, got {recv_err}");
                assert!(!bad_ok && bad_err.contains("timeout_ms"), "expected invalid timeout_ms error, got {bad_err}");
                srv.abort();
            })
            .await;
    }
}
