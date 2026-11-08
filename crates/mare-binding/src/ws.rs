//! `mare.http.websocket`: a client WebSocket for the Responses WebSocket transport (SPEC §4),
//! after Codex `codex-api/src/endpoint/responses_websocket.rs` (Apache-2.0, see
//! THIRD_PARTY_NOTICES.md): one long connection per session, text frames are JSON events,
//! pings are answered, an idle watchdog and the cancel token bound every wait, and a failed
//! handshake reports its HTTP status so the caller can fall back to HTTP.
//!
//! TLS uses the same rustls + platform verifier as `mare.http` (system roots, plus
//! `MARE_CA_CERTIFICATE` / `SSL_CERT_FILE`). Inside a tool call with a restricted network the
//! connection is refused: WebSockets don't go through the shared authorization layer.

use std::sync::Arc;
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
use mare_shared::lua::rt_err;

type Stream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The rustls client config: aws-lc-rs (the provider reqwest uses) + the platform verifier,
/// with a custom CA bundle added when `MARE_CA_CERTIFICATE` / `SSL_CERT_FILE` names one.
fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let extra: Vec<CertificateDer<'static>> = ["MARE_CA_CERTIFICATE", "SSL_CERT_FILE"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .map(|path| {
            CertificateDer::pem_file_iter(&path)
                .map_err(|e| format!("{path}: {e}"))
                .and_then(|it| it.collect::<Result<Vec<_>, _>>().map_err(|e| format!("{path}: {e}")))
        })
        .transpose()?
        .unwrap_or_default();
    #[cfg(not(target_os = "android"))]
    let verifier = if extra.is_empty() {
        rustls_platform_verifier::Verifier::new(provider.clone())
    } else {
        rustls_platform_verifier::Verifier::new_with_extra_roots(extra, provider.clone())
    }
    .map_err(|e| e.to_string())?;
    #[cfg(target_os = "android")]
    let verifier = rustls_platform_verifier::Verifier::new(provider.clone()).map_err(|e| e.to_string())?;
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// Connect: the handshake's HTTP status (when the server answered) is part of the error so the
/// caller can tell "not supported" (e.g. 404/426) from a network failure.
async fn connect(url: &str, headers: Vec<(String, String)>, timeout: Duration) -> Result<Stream, String> {
    let mut req = url.into_client_request().map_err(|e| format!("websocket: invalid url {url}: {e}"))?;
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| format!("websocket: header {k}: {e}"))?;
        let value = HeaderValue::from_str(&v).map_err(|e| format!("websocket: header {k}: {e}"))?;
        req.headers_mut().insert(name, value);
    }
    let connector = if url.starts_with("wss:") { Some(Connector::Rustls(tls_config()?)) } else { None };
    let fut = tokio_tungstenite::connect_async_tls_with_config(req, None, true, connector);
    match tokio::time::timeout(timeout, fut).await {
        Err(_) => Err(format!("websocket: connect timed out after {} ms", timeout.as_millis())),
        Ok(Err(WsError::Http(resp))) => Err(format!("websocket: HTTP {} during the handshake", resp.status().as_u16())),
        Ok(Err(e)) => Err(format!("websocket: {e}")),
        Ok(Ok((s, _resp))) => Ok(s),
    }
}

/// One connection; methods serialize on the inner lock (one request stream at a time, like
/// Codex's per-connection guard).
pub struct Ws {
    inner: Arc<AsyncMutex<Option<Stream>>>,
}

impl UserData for Ws {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // send(text): one text frame
        m.add_async_method("send", |_, this, text: String| async move {
            let mut g = this.inner.lock().await;
            let Some(s) = g.as_mut() else { return Err(rt_err("transport: websocket is closed")) };
            if let Err(e) = s.send(Message::Text(text.into())).await {
                *g = None;
                return Err(rt_err(format!("transport: websocket send: {e}")));
            }
            Ok(())
        });
        // recv({idle_ms?, cancel?}) -> text | nil, reason: the next text frame. Pings are
        // answered; a close frame or EOF returns nil + reason (the connection is gone); the idle
        // watchdog raises a retryable `transport:` error, a cancel raises "aborted".
        m.add_async_method("recv", |_, this, opts: Option<Table>| async move {
            let idle = opts
                .as_ref()
                .and_then(|o| o.get::<Option<u64>>("idle_ms").ok().flatten())
                .map(Duration::from_millis);
            let tok: Option<CancellationToken> = opt_token(&opts);
            let mut g = this.inner.lock().await;
            loop {
                let Some(s) = g.as_mut() else { return Ok((None, Some("websocket is closed".to_string()))) };
                let next = s.next();
                let msg = tokio::select! {
                    m = next => m,
                    _ = async { match &tok { Some(t) => t.cancelled().await, None => std::future::pending().await } } => {
                        return Err(rt_err("aborted"));
                    }
                    _ = async { match idle { Some(d) => tokio::time::sleep(d).await, None => std::future::pending().await } } => {
                        *g = None;
                        return Err(rt_err("transport: idle timeout waiting for websocket"));
                    }
                };
                match msg {
                    Some(Ok(Message::Text(t))) => return Ok((Some(t.to_string()), None)),
                    Some(Ok(Message::Binary(b))) => return Ok((Some(String::from_utf8_lossy(&b).into_owned()), None)),
                    Some(Ok(Message::Ping(p))) => {
                        if let Err(e) = s.send(Message::Pong(p)).await {
                            *g = None;
                            return Err(rt_err(format!("transport: websocket pong: {e}")));
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        *g = None;
                        let why = frame
                            .map(|f| format!("closed ({}: {})", u16::from(f.code), f.reason))
                            .unwrap_or_else(|| "closed".to_string());
                        return Ok((None, Some(why)));
                    }
                    Some(Err(e)) => {
                        *g = None;
                        return Err(rt_err(format!("transport: websocket: {e}")));
                    }
                    None => {
                        *g = None;
                        return Ok((None, Some("closed".to_string())));
                    }
                }
            }
        });
        m.add_async_method("close", |_, this, ()| async move {
            if let Some(mut s) = this.inner.lock().await.take() {
                let _ = s.close(None).await;
            }
            Ok(())
        });
        m.add_async_method("is_closed", |_, this, ()| async move { Ok(this.inner.lock().await.is_none()) });
    }
}

/// `mare.http.websocket { url, headers?, timeout_ms? }` → connection (raises on failure; the
/// message carries `HTTP <status>` when the handshake was answered).
pub fn install(lua: &Lua, http: &Table) -> mlua::Result<()> {
    http.set(
        "websocket",
        lua.create_async_function(|lua, opts: Table| {
            // a restricted network inside a tool call: refuse (fail closed, SPEC §3.6 part 2.5)
            let restricted = crate::exec_ctx::active(&lua)
                .ok()
                .flatten()
                .is_some_and(|a| !matches!(a.policy.network, crate::ossandbox::Network::Open));
            async move {
                if restricted {
                    return Err(rt_err("sandbox: WebSockets aren't available under a restricted network"));
                }
                let url: String = opts.get("url")?;
                let timeout = Duration::from_millis(opts.get::<Option<u64>>("timeout_ms")?.unwrap_or(15_000));
                let mut headers =
                    vec![("user-agent".to_string(), concat!("mare/", env!("CARGO_PKG_VERSION")).to_string())];
                if let Some(h) = opts.get::<Option<Table>>("headers")? {
                    for pair in h.pairs::<String, Value>() {
                        let (k, v) = pair?;
                        if let Value::String(s) = v {
                            headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&k));
                            headers.push((k, s.to_str()?.to_string()));
                        }
                    }
                }
                let s = connect(&url, headers, timeout).await.map_err(rt_err)?;
                Ok(Ws { inner: Arc::new(AsyncMutex::new(Some(s))) })
            }
        })?,
    )
}
