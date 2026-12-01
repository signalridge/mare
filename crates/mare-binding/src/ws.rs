//! `mare.http.websocket`: a client WebSocket for the Responses WebSocket transport
//! (Apache-2.0): one long connection per session, text frames are JSON events,
//! pings are answered, an idle watchdog and the cancel token bound every wait, and a failed
//! handshake reports its HTTP status so the caller can fall back to HTTP.
//!
//! TLS uses the same rustls + platform verifier as `mare.http` (system roots, plus
//! `MARE_CA_CERTIFICATE` / `SSL_CERT_FILE` / `SSL_CERT_DIR`). Inside a tool call with a restricted network the
//! connection is refused: WebSockets don't go through the shared authorization layer.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mlua::{Lua, Table, UserData, UserDataMethods, Value};
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;

use super::task::opt_token;
use mare_shared::lua::{reg, rt_err};
use mare_shared::redact::redact_str;

type Stream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The rustls client config: aws-lc-rs (the provider reqwest uses) + the platform verifier,
/// with the custom CA certificates of `crate::cacerts` added.
fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    let extra = crate::cacerts::load_from_env()?;
    let cfg = crate::cacerts::rustls_client_config(extra)?;
    Ok(Arc::new(cfg))
}

fn filter_ws_addrs(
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
    let connector = if is_tls { Some(Connector::Rustls(tls_config()?)) } else { None };
    let fut = async {
        let raw_addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|e| redact_str(&format!("websocket: {e}")))?
            .collect();
        let addrs = filter_ws_addrs(&host, raw_addrs, crate::http::offline_guard_active())?;
        let tcp = TcpStream::connect(&addrs[..]).await.map_err(|e| redact_str(&format!("websocket: {e}")))?;
        let _ = tcp.set_nodelay(true);
        match tokio_tungstenite::client_async_tls_with_config(req, tcp, None, connector).await {
            Err(WsError::Http(resp)) => Err(format!("websocket: HTTP {} during the handshake", resp.status().as_u16())),
            Err(e) => Err(redact_str(&format!("websocket: {e}"))),
            Ok((s, _resp)) => Ok(s),
        }
    };
    tokio::select! {
        biased;
        _ = mare_shared::cancel::cancel_or_pending(cancel) => Err("aborted".to_string()),
        _ = tokio::time::sleep(timeout) => Err(format!("websocket: connect timed out after {} ms", timeout.as_millis())),
        res = fut => res,
    }
}

static PING_SEQ: AtomicU64 = AtomicU64::new(1);

/// One connection; methods serialize on the inner lock (one request stream at a time).
pub struct Ws {
    inner: Arc<AsyncMutex<Option<Stream>>>,
}

impl UserData for Ws {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // send(text): one text frame
        reg::async_method(m, "mare.WebSocket", "send", |lua, this, text: String| async move {
            crate::exec_gate::check_unpoisoned(&lua)?;
            let mut g = this.inner.lock().await;
            let Some(s) = g.as_mut() else { return Err(rt_err("transport: websocket is closed")) };
            crate::exec_gate::check_unpoisoned(&lua)?;
            if let Err(e) = s.send(Message::Text(text.into())).await {
                *g = None;
                return Err(rt_err(redact_str(&format!("transport: websocket send: {e}"))));
            }
            Ok(())
        });
        // recv({idle_ms?, cancel?}) -> text | nil, reason: the next text frame. Pings are
        // answered; unexpected binary frames close the connection and raise `malformed_response:`;
        // a close frame or EOF returns nil + reason (the connection is gone); the idle
        // watchdog raises a retryable `transport:` error, a cancel raises "aborted".
        reg::async_method(m, "mare.WebSocket", "recv", |_, this, opts: Option<Table>| async move {
            let idle =
                opts.as_ref().and_then(|o| o.get::<Option<u64>>("idle_ms").ok().flatten()).map(Duration::from_millis);
            let tok: Option<CancellationToken> = opt_token(&opts);
            let mut g = this.inner.lock().await;
            loop {
                let Some(s) = g.as_mut() else { return Ok((None, Some("websocket is closed".to_string()))) };
                let next = s.next();
                let msg = tokio::select! {
                    m = next => m,
                    _ = mare_shared::cancel::cancel_or_pending(tok.as_ref()) => {
                        return Err(rt_err("aborted"));
                    }
                    _ = async { match idle { Some(d) => tokio::time::sleep(d).await, None => std::future::pending().await } } => {
                        *g = None;
                        return Err(rt_err("transport: idle timeout waiting for websocket"));
                    }
                };
                match msg {
                    Some(Ok(Message::Text(t))) => return Ok((Some(t.to_string()), None)),
                    Some(Ok(Message::Binary(_))) => {
                        *g = None;
                        return Err(rt_err("malformed_response: unexpected binary websocket frame"));
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if let Err(e) = s.send(Message::Pong(p)).await {
                            *g = None;
                            return Err(rt_err(redact_str(&format!("transport: websocket pong: {e}"))));
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        *g = None;
                        let why = frame
                            .map(|f| redact_str(&format!("closed ({}: {})", u16::from(f.code), f.reason)))
                            .unwrap_or_else(|| "closed".to_string());
                        return Ok((None, Some(why)));
                    }
                    Some(Err(e)) => {
                        *g = None;
                        return Err(rt_err(redact_str(&format!("transport: websocket: {e}"))));
                    }
                    None => {
                        *g = None;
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
            let timeout = Duration::from_millis(
                opts.as_ref()
                    .and_then(|o| o.get::<Option<f64>>("timeout_ms").ok().flatten())
                    .filter(|ms| ms.is_finite() && *ms >= 0.0)
                    .map_or(1_500, |ms| ms as u64),
            );
            let tok: Option<CancellationToken> = opt_token(&opts);
            if tok.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(rt_err("aborted"));
            }
            let mut g = this.inner.lock().await;
            let Some(s) = g.as_mut() else {
                return Ok((false, Some("websocket is closed".to_string())));
            };
            crate::exec_gate::check_unpoisoned(&lua)?;
            let payload = format!("mare-ping-{}", PING_SEQ.fetch_add(1, Ordering::Relaxed)).into_bytes();
            let deadline = tokio::time::Instant::now() + timeout;
            let send_res = tokio::select! {
                biased;
                _ = mare_shared::cancel::cancel_or_pending(tok.as_ref()) => {
                    *g = None;
                    return Err(rt_err("aborted"));
                }
                _ = tokio::time::sleep_until(deadline) => {
                    *g = None;
                    return Ok((false, Some(format!("ping timed out after {} ms", timeout.as_millis()))));
                }
                r = s.send(Message::Ping(payload.clone().into())) => r,
            };
            if let Err(e) = send_res {
                *g = None;
                return Ok((false, Some(redact_str(&format!("ping send: {e}")))));
            }
            loop {
                let msg = tokio::select! {
                    biased;
                    _ = mare_shared::cancel::cancel_or_pending(tok.as_ref()) => {
                        *g = None;
                        return Err(rt_err("aborted"));
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        *g = None;
                        return Ok((false, Some(format!("pong timed out after {} ms", timeout.as_millis()))));
                    }
                    m = s.next() => m,
                };
                match msg {
                    Some(Ok(Message::Pong(p))) if p.as_ref() == payload.as_slice() => {
                        return Ok((true, None));
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Ping(p))) => {
                        let pong_res = tokio::select! {
                            biased;
                            _ = mare_shared::cancel::cancel_or_pending(tok.as_ref()) => {
                                *g = None;
                                return Err(rt_err("aborted"));
                            }
                            _ = tokio::time::sleep_until(deadline) => {
                                *g = None;
                                return Ok((false, Some(format!("pong reply timed out after {} ms", timeout.as_millis()))));
                            }
                            r = s.send(Message::Pong(p)) => r,
                        };
                        if let Err(e) = pong_res {
                            *g = None;
                            return Ok((false, Some(redact_str(&format!("pong reply: {e}")))));
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        *g = None;
                        let why = frame
                            .map(|f| redact_str(&format!("closed ({}: {})", u16::from(f.code), f.reason)))
                            .unwrap_or_else(|| "closed".to_string());
                        return Ok((false, Some(why)));
                    }
                    Some(Ok(_)) => {
                        *g = None;
                        return Ok((false, Some("unexpected frame during ping".to_string())));
                    }
                    Some(Err(e)) => {
                        *g = None;
                        return Ok((false, Some(redact_str(&format!("ping recv: {e}")))));
                    }
                    None => {
                        *g = None;
                        return Ok((false, Some("closed".to_string())));
                    }
                }
            }
        });
        reg::async_method(m, "mare.WebSocket", "close", |_, this, ()| async move {
            if let Some(mut s) = this.inner.lock().await.take() {
                let _ = s.close(None).await;
            }
            Ok(())
        });
        reg::async_method(m, "mare.WebSocket", "is_closed", |_, this, ()| async move {
            Ok(this.inner.lock().await.is_none())
        });
    }
}

/// `mare.http.websocket { url, headers?, timeout_ms?, cancel? }` → connection (raises on failure;
/// the message carries `HTTP <status>` when the handshake was answered, or `"aborted"` on cancel).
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
            let timeout = Duration::from_millis(opts.get::<Option<u64>>("timeout_ms")?.unwrap_or(15_000));
            let tok: Option<CancellationToken> = opt_token(&Some(opts.clone()));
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
            let s = connect(&url, headers, timeout, tok.as_ref()).await.map_err(|e| rt_err(redact_str(&e)))?;
            Ok(Ws { inner: Arc::new(AsyncMutex::new(Some(s))) })
        }
    })
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    #[tokio::test]
    async fn ws_connect_enforces_offline_guard_and_allows_loopback() {
        // Non-loopback hostnames and literal IPs must be rejected.
        for bad in ["ws://example.com:8080/ws", "ws://1.1.1.1:8080/ws", "wss://[2001:db8::1]:8080/ws"] {
            let err = connect(bad, vec![], Duration::from_secs(2), None).await.unwrap_err();
            assert!(err.contains("offline test guard"), "expected offline guard for {bad}, got: {err}");
        }

        // Resolved non-loopback IP (e.g. poisoned *.localhost) must be rejected.
        let public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 8080);
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let err = filter_ws_addrs("evil.localhost", vec![public], true).unwrap_err();
        assert!(err.contains("offline test guard"), "expected offline guard for non-loopback resolution, got: {err}");
        assert_eq!(filter_ws_addrs("evil.localhost", vec![public, loopback], true).unwrap(), vec![loopback]);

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
            connect(&format!("ws://127.0.0.1:{port}/"), vec![], Duration::from_secs(2), None).await.unwrap();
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
                let bad_scheme =
                    connect("http://127.0.0.1:80/", vec![], Duration::from_secs(2), None).await.unwrap_err();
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
}
