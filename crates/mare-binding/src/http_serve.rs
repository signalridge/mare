//! `mare.http.serve`: loopback-only HTTP/1.1, streaming/SSE, and WebSocket server primitive (SPEC §5.13).
//!
//! Built on `hyper` (HTTP/1.1 + upgrades) and `tokio-tungstenite` (WebSocket framing).
//! Defaults to `127.0.0.1` (ephemeral port `0` if omitted), rejects non-loopback bind hosts,
//! and validates incoming `Host` headers against loopback names/IPs to prevent DNS rebinding.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use mlua::{Lua, LuaSerdeExt, MultiValue, Table, UserData, UserDataFields, UserDataMethods, Value};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_util::sync::CancellationToken;

use crate::task::{Token, opt_token};
use mare_shared::lua::{nil_err, rt_err};

const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_CONCURRENCY: usize = 64;
const DEFAULT_MAX_CONNECTIONS: usize = 256;
const STREAM_QUEUE_CAPACITY: usize = 16;
const WS_QUEUE_CAPACITY: usize = 64;

type ServeBody = BoxBody<Bytes, std::io::Error>;

struct CancelOnDrop(Option<CancellationToken>);

impl CancelOnDrop {
    fn new(token: CancellationToken) -> Self {
        Self(Some(token))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(tok) = self.0.take() {
            tok.cancel();
        }
    }
}

struct ReceiverStreamBody {
    rx: mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>,
    _cancel_guard: CancelOnDrop,
}

impl Body for ReceiverStreamBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.rx.poll_recv(cx)
    }
}

fn empty_body() -> ServeBody {
    Empty::<Bytes>::new().map_err(|never| match never {}).boxed()
}

fn full_body(bytes: impl Into<Bytes>) -> ServeBody {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed()
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

/// Returns true only for loopback hostnames/IPs (`127.0.0.0/8`, `::1`, `localhost`).
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(is_loopback_ip)
}

/// Validates an HTTP `Host` header value (with optional `:port`) as a loopback name or IP.
/// Rejects non-loopback hosts, malformed ports, and unbracketed IPv6 literals (DNS rebinding protection).
pub fn is_valid_loopback_host_header(raw: &str) -> bool {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if !after.is_empty() && after.strip_prefix(':').is_none_or(|p| p.parse::<u16>().is_err()) {
            return false;
        }
        return addr.parse::<Ipv6Addr>().is_ok_and(|v6| is_loopback_ip(IpAddr::V6(v6)));
    }
    let host_part = match s.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => h,
        Some(_) => return false,
        None => s,
    };
    host_part.eq_ignore_ascii_case("localhost") || host_part.parse::<Ipv4Addr>().is_ok_and(|v4| v4.is_loopback())
}

#[derive(Clone, Default)]
struct ActiveTasks {
    inner: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl ActiveTasks {
    fn push(&self, handle: JoinHandle<()>) {
        if let Ok(mut g) = self.inner.lock() {
            g.retain(|h| !h.is_finished());
            g.push(handle);
        }
    }

    fn drain(&self) -> Vec<JoinHandle<()>> {
        self.inner.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default()
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

fn header_contains_token(headers: &HeaderMap, name: &str, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| s.split(',').any(|part| part.trim().eq_ignore_ascii_case(token)))
}

fn check_auth_token(headers: &HeaderMap, query: &[(String, String)], expected: &str, is_ws_upgrade: bool) -> bool {
    if let Some(auth) = headers.get(http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        let trimmed = auth.trim();
        if trimmed.len() > 7
            && trimmed[..7].eq_ignore_ascii_case("bearer ")
            && ct_eq(trimmed[7..].trim().as_bytes(), expected.as_bytes())
        {
            return true;
        }
    }
    if let Some(tok) = headers.get("x-mare-token").and_then(|v| v.to_str().ok())
        && ct_eq(tok.trim().as_bytes(), expected.as_bytes())
    {
        return true;
    }
    if is_ws_upgrade {
        for (k, v) in query {
            if k == "token" && ct_eq(v.as_bytes(), expected.as_bytes()) {
                return true;
            }
        }
    }
    false
}

/// Server-side WebSocket connection with bounded inbound/outbound queues for backpressure.
pub struct ServerWs {
    out_tx: Arc<AsyncMutex<Option<mpsc::Sender<Message>>>>,
    in_rx: Arc<AsyncMutex<mpsc::Receiver<Result<Message, String>>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    cancel: CancellationToken,
}

impl ServerWs {
    fn from_stream<S>(
        ws: WebSocketStream<S>,
        cancel: CancellationToken,
        tasks: &ActiveTasks,
        conn_permit: Arc<tokio::sync::OwnedSemaphorePermit>,
    ) -> Self
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + 'static,
    {
        let (mut sink, mut stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::channel::<Message>(WS_QUEUE_CAPACITY);
        let (in_tx, in_rx) = mpsc::channel::<Result<Message, String>>(WS_QUEUE_CAPACITY);
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed_w = closed.clone();
        let closed_r = closed.clone();
        let cancel_w = cancel.clone();
        let cancel_r = cancel.clone();
        let pong_tx = out_tx.clone();
        let conn_permit_w = conn_permit.clone();

        let w_handle = tokio::task::spawn_local(async move {
            let _conn_permit = conn_permit_w;
            loop {
                let msg = tokio::select! {
                    _ = cancel_w.cancelled() => break,
                    m = out_rx.recv() => match m {
                        Some(m) => m,
                        None => break,
                    }
                };
                let is_close = matches!(msg, Message::Close(_));
                if sink.send(msg).await.is_err() || is_close {
                    break;
                }
            }
            closed_w.store(true, std::sync::atomic::Ordering::SeqCst);
            cancel_w.cancel();
            let _ = sink.close().await;
        });
        tasks.push(w_handle);

        let r_handle = tokio::task::spawn_local(async move {
            let _conn_permit = conn_permit;
            loop {
                let item = tokio::select! {
                    _ = cancel_r.cancelled() => break,
                    it = stream.next() => match it {
                        Some(it) => it,
                        None => break,
                    }
                };
                match item {
                    Ok(Message::Ping(p)) => {
                        let _ = pong_tx.try_send(Message::Pong(p));
                    }
                    Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
                    Ok(msg @ Message::Close(_)) => {
                        let _ = in_tx.try_send(Ok(msg));
                        break;
                    }
                    Ok(msg @ (Message::Text(_) | Message::Binary(_))) => {
                        tokio::select! {
                            _ = cancel_r.cancelled() => break,
                            res = in_tx.send(Ok(msg)) => if res.is_err() { break; }
                        }
                    }
                    Err(e) => {
                        let _ = in_tx.try_send(Err(e.to_string()));
                        break;
                    }
                }
            }
            closed_r.store(true, std::sync::atomic::Ordering::SeqCst);
            cancel_r.cancel();
        });
        tasks.push(r_handle);

        Self {
            out_tx: Arc::new(AsyncMutex::new(Some(out_tx))),
            in_rx: Arc::new(AsyncMutex::new(in_rx)),
            closed,
            cancel,
        }
    }
}

impl UserData for ServerWs {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_async_method("send", |lua, this, (data, opts): (mlua::LuaString, Option<Table>)| async move {
            let binary = opts.as_ref().and_then(|o| o.get::<Option<bool>>("binary").ok().flatten()).unwrap_or(false);
            let msg = if binary {
                Message::Binary(Bytes::copy_from_slice(&data.as_bytes()))
            } else {
                let text = data.to_str().map_err(|_| rt_err("websocket text must be valid UTF-8"))?;
                Message::Text(text.to_owned().into())
            };
            let tx = {
                let g = this.out_tx.lock().await;
                g.clone()
            };
            let Some(tx) = tx else {
                return Err(rt_err("transport: websocket is closed"));
            };
            let _ = lua;
            tx.send(msg).await.map_err(|_| rt_err("transport: websocket is closed"))?;
            Ok(())
        });

        m.add_async_method("recv", |lua, this, opts: Option<Table>| async move {
            let idle = opts
                .as_ref()
                .and_then(|o| o.get::<Option<u64>>("idle_ms").ok().flatten())
                .map(Duration::from_millis);
            let tok: Option<CancellationToken> = opt_token(&opts);
            let mut rx = this.in_rx.lock().await;
            let item = tokio::select! {
                m = rx.recv() => m,
                _ = this.cancel.cancelled() => {
                    this.closed.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Ok((None::<mlua::LuaString>, Some("closed".to_string()), None::<bool>));
                }
                _ = async { match &tok { Some(t) => t.cancelled().await, None => std::future::pending().await } } => {
                    return Err(rt_err("aborted"));
                }
                _ = async { match idle { Some(d) => tokio::time::sleep(d).await, None => std::future::pending().await } } => {
                    return Err(rt_err("transport: idle timeout waiting for websocket"));
                }
            };
            match item {
                Some(Ok(Message::Text(t))) => {
                    let s = lua.create_string(t.as_bytes())?;
                    Ok((Some(s), None, Some(false)))
                }
                Some(Ok(Message::Binary(b))) => {
                    let s = lua.create_string(&b)?;
                    Ok((Some(s), None, Some(true)))
                }
                Some(Ok(Message::Close(frame))) => {
                    this.closed.store(true, std::sync::atomic::Ordering::SeqCst);
                    let why = frame
                        .map(|f| format!("closed ({}: {})", u16::from(f.code), f.reason))
                        .unwrap_or_else(|| "closed".to_string());
                    Ok((None, Some(why), None))
                }
                Some(Ok(_)) => Ok((None, Some("closed".to_string()), None)),
                Some(Err(e)) => {
                    this.closed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Err(rt_err(format!("transport: websocket: {e}")))
                }
                None => {
                    this.closed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok((None, Some("closed".to_string()), None))
                }
            }
        });

        m.add_async_method("close", |_, this, opts: Option<Table>| async move {
            this.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            let tx = this.out_tx.lock().await.take();
            if let Some(tx) = tx {
                let code = opts.as_ref().and_then(|o| o.get::<Option<u16>>("code").ok().flatten()).unwrap_or(1000);
                let reason =
                    opts.as_ref().and_then(|o| o.get::<Option<String>>("reason").ok().flatten()).unwrap_or_default();
                let frame = CloseFrame { code: CloseCode::from(code), reason: reason.into() };
                let _ = tx.send(Message::Close(Some(frame))).await;
            }
            Ok(())
        });

        m.add_method("is_closed", |_, this, ()| Ok(this.closed.load(std::sync::atomic::Ordering::SeqCst)));
    }
}

struct UpgradeState {
    on_upgrade: Option<OnUpgrade>,
    ws_key: Option<String>,
    resp_tx: Option<oneshot::Sender<hyper::Response<ServeBody>>>,
    conn_permit: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

struct ReqBodyState {
    incoming: Option<Incoming>,
    max_body_bytes: usize,
    read_bytes: usize,
}

/// Incoming HTTP request passed to `mare.http.serve` handler.
pub struct HttpRequest {
    method: String,
    path: String,
    raw_query: Option<String>,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    cancel: CancellationToken,
    tasks: ActiveTasks,
    body: Arc<AsyncMutex<ReqBodyState>>,
    upgrade: Arc<AsyncMutex<UpgradeState>>,
}

impl HttpRequest {
    async fn read_all_body(&self) -> Result<Vec<u8>, String> {
        let mut st = self.body.lock().await;
        let Some(mut inc) = st.incoming.take() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        while let Some(frame_res) = inc.frame().await {
            let frame = frame_res.map_err(|e| format!("request body read: {e}"))?;
            if let Ok(data) = frame.into_data() {
                st.read_bytes = st.read_bytes.saturating_add(data.len());
                if st.read_bytes > st.max_body_bytes {
                    return Err(format!("request body exceeds {} bytes", st.max_body_bytes));
                }
                out.extend_from_slice(&data);
            }
        }
        Ok(out)
    }
}

impl UserData for HttpRequest {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("method", |_, this| Ok(this.method.clone()));
        f.add_field_method_get("path", |_, this| Ok(this.path.clone()));
        f.add_field_method_get("raw_query", |_, this| Ok(this.raw_query.clone()));
        f.add_field_method_get("query", |lua, this| {
            let t = lua.create_table()?;
            for (k, v) in &this.query {
                t.set(k.as_str(), v.as_str())?;
            }
            Ok(t)
        });
        f.add_field_method_get("headers", |lua, this| {
            let t = lua.create_table()?;
            for (k, v) in &this.headers {
                t.set(k.as_str(), v.as_str())?;
            }
            Ok(t)
        });
        f.add_field_method_get("cancel", |_, this| Ok(Token(this.cancel.clone())));
    }

    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_async_method("read", |lua, this, ()| async move {
            let mut st = this.body.lock().await;
            let Some(inc) = st.incoming.as_mut() else {
                return Ok(MultiValue::from_vec(vec![Value::Nil]));
            };
            loop {
                match inc.frame().await {
                    Some(Ok(frame)) => {
                        if let Ok(data) = frame.into_data() {
                            if data.is_empty() {
                                continue;
                            }
                            st.read_bytes = st.read_bytes.saturating_add(data.len());
                            if st.read_bytes > st.max_body_bytes {
                                st.incoming = None;
                                return nil_err(&lua, format!("request body exceeds {} bytes", st.max_body_bytes));
                            }
                            let s = lua.create_string(&data)?;
                            return Ok(MultiValue::from_vec(vec![Value::String(s)]));
                        }
                    }
                    Some(Err(e)) => {
                        st.incoming = None;
                        return nil_err(&lua, format!("request body read: {e}"));
                    }
                    None => {
                        st.incoming = None;
                        return Ok(MultiValue::from_vec(vec![Value::Nil]));
                    }
                }
            }
        });

        m.add_async_method("body", |lua, this, ()| async move {
            match this.read_all_body().await {
                Ok(bytes) => {
                    let s = lua.create_string(&bytes)?;
                    Ok(MultiValue::from_vec(vec![Value::String(s)]))
                }
                Err(e) => nil_err(&lua, e),
            }
        });

        m.add_async_method("text", |lua, this, ()| async move {
            match this.read_all_body().await {
                Ok(bytes) => {
                    let s = String::from_utf8(bytes).map_err(|e| rt_err(format!("invalid UTF-8 body: {e}")))?;
                    Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(&s)?)]))
                }
                Err(e) => nil_err(&lua, e),
            }
        });

        m.add_async_method("json", |lua, this, ()| async move {
            match this.read_all_body().await {
                Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                    Ok(v) => Ok(MultiValue::from_vec(vec![lua.to_value(&v)?])),
                    Err(e) => nil_err(&lua, format!("invalid JSON body: {e}")),
                },
                Err(e) => nil_err(&lua, e),
            }
        });

        m.add_async_method("upgrade", |lua, this, ()| async move {
            let (on_upgrade, ws_key, resp_tx, conn_permit) = {
                let mut g = this.upgrade.lock().await;
                let Some(on_upgrade) = g.on_upgrade.take() else {
                    return nil_err(&lua, "not a websocket upgrade request (or already upgraded)");
                };
                let Some(ws_key) = g.ws_key.take() else {
                    return nil_err(&lua, "missing Sec-WebSocket-Key");
                };
                let Some(resp_tx) = g.resp_tx.take() else {
                    return nil_err(&lua, "response already sent");
                };
                let Some(conn_permit) = g.conn_permit.take() else {
                    return nil_err(&lua, "connection permit already released");
                };
                (on_upgrade, ws_key, resp_tx, conn_permit)
            };

            let accept = derive_accept_key(ws_key.as_bytes());
            let resp = hyper::Response::builder()
                .status(StatusCode::SWITCHING_PROTOCOLS)
                .header(http::header::UPGRADE, "websocket")
                .header(http::header::CONNECTION, "Upgrade")
                .header("Sec-WebSocket-Accept", accept)
                .body(empty_body())
                .map_err(rt_err)?;

            if resp_tx.send(resp).is_err() {
                return nil_err(&lua, "connection closed before upgrade");
            }

            let upgraded = match on_upgrade.await {
                Ok(u) => u,
                Err(e) => return nil_err(&lua, format!("websocket upgrade failed: {e}")),
            };

            let ws = WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None).await;
            let ud = lua.create_userdata(ServerWs::from_stream(ws, this.cancel.clone(), &this.tasks, conn_permit))?;
            Ok(MultiValue::from_vec(vec![Value::UserData(ud)]))
        });
    }
}

fn format_sse_event(t: &Table) -> mlua::Result<String> {
    let mut out = String::new();
    if let Some(id) = t.get::<Option<String>>("id")? {
        out.push_str("id: ");
        out.push_str(&id.replace(['\r', '\n'], ""));
        out.push('\n');
    }
    if let Some(ev) = t.get::<Option<String>>("event")? {
        out.push_str("event: ");
        out.push_str(&ev.replace(['\r', '\n'], ""));
        out.push('\n');
    }
    if let Some(retry) = t.get::<Option<u64>>("retry")? {
        use std::fmt::Write;
        let _ = writeln!(out, "retry: {retry}");
    }
    if let Some(data) = t.get::<Option<String>>("data")? {
        for line in data.split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            out.push_str("data: ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push('\n');
    Ok(out)
}

fn build_lua_response(
    lua: &Lua,
    ectx: Option<Table>,
    val: Value,
    req_cancel: CancellationToken,
    tasks: &ActiveTasks,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> mlua::Result<hyper::Response<ServeBody>> {
    match val {
        Value::Nil => hyper::Response::builder().status(StatusCode::NO_CONTENT).body(empty_body()).map_err(rt_err),
        Value::Table(t) => {
            let status_u16 = t.get::<Option<u16>>("status")?.unwrap_or(200);
            let status = StatusCode::from_u16(status_u16).map_err(rt_err)?;
            let mut builder = hyper::Response::builder().status(status);
            let mut has_content_type = false;

            if let Some(headers) = t.get::<Option<Table>>("headers")? {
                for pair in headers.pairs::<String, String>() {
                    let (k, v) = pair?;
                    if k.eq_ignore_ascii_case("content-type") {
                        has_content_type = true;
                    }
                    let name = HeaderName::from_bytes(k.as_bytes()).map_err(rt_err)?;
                    let value = HeaderValue::from_str(&v).map_err(rt_err)?;
                    builder = builder.header(name, value);
                }
            }

            let body_val: Value = t.get("body")?;
            let body = match body_val {
                Value::Nil => empty_body(),
                Value::String(s) => full_body(Bytes::copy_from_slice(&s.as_bytes())),
                Value::Function(gen_fn) => {
                    if !has_content_type {
                        builder = builder.header(http::header::CONTENT_TYPE, "text/event-stream; charset=utf-8");
                    }
                    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(STREAM_QUEUE_CAPACITY);
                    let lua_c = lua.clone();
                    let stream_cancel = req_cancel.clone();
                    let gen_handle = tokio::task::spawn_local(async move {
                        let _permit = permit;
                        loop {
                            if req_cancel.is_cancelled() || tx.is_closed() {
                                break;
                            }
                            let next = tokio::select! {
                                _ = req_cancel.cancelled() => break,
                                _ = tx.closed() => break,
                                res = mare_shared::exec_ctx::call_in::<Value>(&lua_c, ectx.clone(), gen_fn.clone(), ()) => res,
                            };
                            match next {
                                Ok(Value::Nil) => break,
                                Ok(Value::String(s)) => {
                                    let b = Bytes::copy_from_slice(&s.as_bytes());
                                    tokio::select! {
                                        _ = req_cancel.cancelled() => break,
                                        res = tx.send(Ok(Frame::data(b))) => if res.is_err() { break; }
                                    }
                                }
                                Ok(Value::Table(ev)) => match format_sse_event(&ev) {
                                    Ok(s) => tokio::select! {
                                        _ = req_cancel.cancelled() => break,
                                        res = tx.send(Ok(Frame::data(Bytes::from(s)))) => if res.is_err() { break; }
                                    },
                                    Err(e) => {
                                        let _ = tx.try_send(Err(std::io::Error::other(e.to_string())));
                                        break;
                                    }
                                },
                                Ok(other) => {
                                    let _ = tx.try_send(Err(std::io::Error::other(format!(
                                        "stream generator yielded unsupported type: {}",
                                        other.type_name()
                                    ))));
                                    break;
                                }
                                Err(e) => {
                                    let _ = tx.try_send(Err(std::io::Error::other(e.to_string())));
                                    break;
                                }
                            }
                        }
                    });
                    tasks.push(gen_handle);
                    ReceiverStreamBody { rx, _cancel_guard: CancelOnDrop::new(stream_cancel) }.boxed()
                }
                other => {
                    return Err(rt_err(format!("response body must be string or function, got {}", other.type_name())));
                }
            };

            builder.body(body).map_err(rt_err)
        }
        other => Err(rt_err(format!("handler must return a response table or nil, got {}", other.type_name()))),
    }
}

fn plain_status_response(status: StatusCode, msg: &'static str) -> hyper::Response<ServeBody> {
    hyper::Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(full_body(msg))
        .unwrap_or_else(|_| hyper::Response::new(empty_body()))
}

#[derive(Clone)]
struct ServeCtx {
    lua: Lua,
    ectx: Option<Table>,
    handler: mlua::Function,
    token: Option<Arc<String>>,
    max_body_bytes: usize,
    shutdown: CancellationToken,
    tasks: ActiveTasks,
    req_sem: Arc<Semaphore>,
}

async fn acquire_permit(
    sem: &Arc<Semaphore>,
    shutdown: &CancellationToken,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => None,
        res = sem.clone().acquire_owned() => res.ok(),
    }
}

async fn handle_http_request(
    mut req: hyper::Request<Incoming>,
    ctx: ServeCtx,
    conn_permit: Arc<tokio::sync::OwnedSemaphorePermit>,
) -> Result<hyper::Response<ServeBody>, std::convert::Infallible> {
    let mut host_iter = req.headers().get_all(http::header::HOST).iter();
    let Some(host_val) = host_iter.next() else {
        return Ok(plain_status_response(StatusCode::FORBIDDEN, "missing Host header"));
    };
    if host_iter.next().is_some() {
        return Ok(plain_status_response(StatusCode::BAD_REQUEST, "duplicate Host header"));
    }
    let Ok(host_str) = host_val.to_str() else {
        return Ok(plain_status_response(StatusCode::FORBIDDEN, "invalid Host header"));
    };
    if !is_valid_loopback_host_header(host_str) {
        return Ok(plain_status_response(StatusCode::FORBIDDEN, "forbidden Host header"));
    }

    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let raw_query = req.uri().query().map(|q| q.to_string());
    let query: Vec<(String, String)> = raw_query
        .as_deref()
        .map(|q| url::form_urlencoded::parse(q.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
        .unwrap_or_default();

    let is_ws_upgrade = req.method() == http::Method::GET
        && header_contains_token(req.headers(), "connection", "upgrade")
        && header_contains_token(req.headers(), "upgrade", "websocket")
        && req.headers().get("sec-websocket-version").and_then(|v| v.to_str().ok()) == Some("13")
        && req.headers().contains_key("sec-websocket-key");

    if let Some(expected) = ctx.token.as_deref()
        && !check_auth_token(req.headers(), &query, expected, is_ws_upgrade)
    {
        let mut resp = plain_status_response(StatusCode::UNAUTHORIZED, "unauthorized");
        resp.headers_mut().insert(http::header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return Ok(resp);
    }

    let mut headers_vec: Vec<(String, String)> = Vec::new();
    for (k, v) in req.headers() {
        let key = k.as_str().to_ascii_lowercase();
        if let Ok(val) = v.to_str() {
            if let Some((_, existing)) = headers_vec.iter_mut().find(|(ek, _)| ek == &key) {
                existing.push_str(", ");
                existing.push_str(val);
            } else {
                headers_vec.push((key, val.to_string()));
            }
        }
    }

    let (on_upgrade, ws_key) = if is_ws_upgrade {
        let key = req.headers().get("sec-websocket-key").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
        let upg = hyper::upgrade::on(&mut req);
        (Some(upg), key)
    } else {
        (None, None)
    };

    let Some(permit) = acquire_permit(&ctx.req_sem, &ctx.shutdown).await else {
        return Ok(plain_status_response(StatusCode::SERVICE_UNAVAILABLE, "server closed"));
    };

    let incoming = req.into_body();
    let (resp_tx, resp_rx) = oneshot::channel::<hyper::Response<ServeBody>>();
    let upgrade_state = Arc::new(AsyncMutex::new(UpgradeState {
        on_upgrade,
        ws_key,
        resp_tx: Some(resp_tx),
        conn_permit: Some(conn_permit),
    }));

    let req_cancel = ctx.shutdown.child_token();
    let mut cancel_guard = CancelOnDrop::new(req_cancel.clone());
    let req_ud = HttpRequest {
        method,
        path,
        raw_query,
        query,
        headers: headers_vec,
        cancel: req_cancel.clone(),
        tasks: ctx.tasks.clone(),
        body: Arc::new(AsyncMutex::new(ReqBodyState {
            incoming: Some(incoming),
            max_body_bytes: ctx.max_body_bytes,
            read_bytes: 0,
        })),
        upgrade: upgrade_state.clone(),
    };

    let lua_c = ctx.lua.clone();
    let ectx_c = ctx.ectx.clone();
    let handler_c = ctx.handler.clone();
    let tasks_c = ctx.tasks.clone();
    let handler_handle = tokio::task::spawn_local(async move {
        let res = mare_shared::exec_ctx::call_in::<Value>(&lua_c, ectx_c.clone(), handler_c, req_ud).await;
        let resp = match res {
            Ok(val) => match build_lua_response(&lua_c, ectx_c, val, req_cancel, &tasks_c, permit) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("mare.http.serve response error: {e}");
                    plain_status_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
                }
            },
            Err(e) => {
                tracing::warn!("mare.http.serve handler error: {e}");
                plain_status_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
            }
        };
        let mut ug = upgrade_state.lock().await;
        ug.conn_permit.take();
        if let Some(tx) = ug.resp_tx.take() {
            let _ = tx.send(resp);
        }
    });
    ctx.tasks.push(handler_handle);

    let resp = tokio::select! {
        biased;
        _ = ctx.shutdown.cancelled() => plain_status_response(StatusCode::SERVICE_UNAVAILABLE, "server closed"),
        r = resp_rx => match r {
            Ok(r) if !ctx.shutdown.is_cancelled() => {
                cancel_guard.disarm();
                r
            }
            Ok(_) => plain_status_response(StatusCode::SERVICE_UNAVAILABLE, "server closed"),
            Err(_) => plain_status_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error"),
        }
    };
    Ok(resp)
}

async fn serve_stream<S>(io: S, ctx: ServeCtx, conn_permit: Arc<tokio::sync::OwnedSemaphorePermit>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let shutdown = ctx.shutdown.clone();
    let svc = service_fn(move |req| handle_http_request(req, ctx.clone(), conn_permit.clone()));
    let mut conn = http1::Builder::new().serve_connection(TokioIo::new(io), svc).with_upgrades();
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {}
        res = &mut conn => {
            if let Err(e) = res {
                tracing::debug!("mare.http.serve connection ended: {e}");
            }
        }
    }
}

/// Handle returned by `mare.http.serve`.
pub struct HttpServer {
    addr: SocketAddr,
    shutdown: CancellationToken,
    task: Arc<AsyncMutex<Option<JoinHandle<()>>>>,
    tasks: ActiveTasks,
}

impl HttpServer {
    async fn close_async(&self) {
        self.shutdown.cancel();
        if let Some(handle) = self.task.lock().await.take() {
            let _ = handle.await;
        }
        let me = tokio::task::try_id();
        for handle in self.tasks.drain() {
            if Some(handle.id()) != me {
                handle.abort();
                let _ = handle.await;
            }
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Ok(mut g) = self.task.try_lock()
            && let Some(handle) = g.take()
        {
            handle.abort();
        }
        for handle in self.tasks.drain() {
            handle.abort();
        }
    }
}

impl UserData for HttpServer {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("addr", |_, this, ()| Ok(this.addr.to_string()));
        m.add_method("port", |_, this, ()| Ok(this.addr.port()));
        m.add_async_method("close", |_, this, ()| async move {
            this.close_async().await;
            Ok(())
        });
    }
}

fn parse_limit(opts: &Table, key: &str, default: usize) -> mlua::Result<Result<usize, String>> {
    match opts.get::<Option<i64>>(key)? {
        Some(n) if n <= 0 => Ok(Err(format!("{key} must be at least 1"))),
        Some(n) => Ok(Ok((n as usize).min(Semaphore::MAX_PERMITS))),
        None => Ok(Ok(default.min(Semaphore::MAX_PERMITS))),
    }
}

async fn serve(lua: Lua, opts: Table) -> mlua::Result<MultiValue> {
    let host: String = opts.get::<Option<String>>("host")?.unwrap_or_else(|| "127.0.0.1".into());
    let port: u16 = opts.get::<Option<u16>>("port")?.unwrap_or(0);
    let handler: mlua::Function = opts.get("handler")?;
    let max_body_bytes = opts.get::<Option<usize>>("max_body_bytes")?.unwrap_or(DEFAULT_MAX_BODY_BYTES);
    let max_concurrency = match parse_limit(&opts, "max_concurrency", DEFAULT_MAX_CONCURRENCY)? {
        Ok(n) => n,
        Err(msg) => return nil_err(&lua, msg),
    };
    let max_connections = match parse_limit(&opts, "max_connections", max_concurrency.max(DEFAULT_MAX_CONNECTIONS))? {
        Ok(n) => n,
        Err(msg) => return nil_err(&lua, msg),
    };
    let token: Option<String> = opts.get::<Option<String>>("token")?.filter(|s| !s.is_empty());

    if !is_loopback_host(&host) {
        return nil_err(&lua, format!("mare.http.serve only binds loopback addresses, got '{host}'"));
    }

    let listener = match TcpListener::bind((host.as_str(), port)).await {
        Ok(l) => l,
        Err(e) => return nil_err(&lua, format!("cannot listen on {host}:{port}: {e}")),
    };
    let local_addr = match listener.local_addr() {
        Ok(a) => a,
        Err(e) => return nil_err(&lua, format!("local_addr: {e}")),
    };
    if !is_loopback_ip(local_addr.ip()) {
        return nil_err(&lua, format!("mare.http.serve bound non-loopback address {}", local_addr.ip()));
    }

    let shutdown = CancellationToken::new();
    let shutdown_loop = shutdown.clone();
    let tasks = ActiveTasks::default();
    let tasks_loop = tasks.clone();
    let conn_sem = Arc::new(Semaphore::new(max_connections));
    let ctx = ServeCtx {
        lua: lua.clone(),
        ectx: mare_shared::exec_ctx::current(&lua),
        handler,
        token: token.map(Arc::new),
        max_body_bytes,
        shutdown: shutdown.clone(),
        tasks: tasks.clone(),
        req_sem: Arc::new(Semaphore::new(max_concurrency)),
    };

    let task = tokio::task::spawn_local(async move {
        loop {
            let Some(conn_permit) = acquire_permit(&conn_sem, &shutdown_loop).await else {
                break;
            };
            let stream = tokio::select! {
                _ = shutdown_loop.cancelled() => break,
                res = listener.accept() => match res {
                    Ok((s, _)) => s,
                    Err(e) => {
                        tracing::debug!("mare.http.serve accept error: {e}");
                        break;
                    }
                }
            };
            let ctx_conn = ctx.clone();
            let conn_permit = Arc::new(conn_permit);
            let conn_handle = tokio::task::spawn_local(async move {
                serve_stream(stream, ctx_conn, conn_permit).await;
            });
            tasks_loop.push(conn_handle);
        }
    });

    let srv = HttpServer { addr: local_addr, shutdown, task: Arc::new(AsyncMutex::new(Some(task))), tasks };
    Ok(MultiValue::from_vec(vec![Value::UserData(lua.create_userdata(srv)?)]))
}

pub fn install(lua: &Lua, http: &Table) -> mlua::Result<()> {
    http.set(
        "serve",
        lua.create_async_function(|lua, opts: Table| {
            let barrier = crate::exec_gate::check_unpoisoned(&lua);
            let host = opts.get::<Option<String>>("host").ok().flatten().unwrap_or_else(|| "127.0.0.1".into());
            let pre = crate::exec_ctx::check(&lua, "network", &host);
            async move {
                barrier?;
                pre?;
                serve(lua, opts).await
            }
        })?,
    )
}

#[cfg(test)]
#[path = "http_serve_tests.rs"]
mod tests;
