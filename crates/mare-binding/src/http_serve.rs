//! `mare.http.serve`: loopback-only HTTP/1.1, streaming/SSE, and WebSocket server primitive (SPEC §5.13).
//!
//! Built on `hyper` (HTTP/1.1 + upgrades) and `tokio-tungstenite` (WebSocket framing).
//! Defaults to `127.0.0.1` (ephemeral port `0` if omitted), rejects non-loopback bind hosts,
//! and validates incoming `Host` headers against loopback names/IPs to prevent DNS rebinding.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use bytes::Bytes;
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
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::sync::CancellationToken;

use crate::task::{Token, opt_token};
use mare_shared::lua::{nil_err, rt_err};

const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_CONCURRENCY: usize = 64;
const DEFAULT_MAX_CONNECTIONS: usize = 256;
const STREAM_QUEUE_CAPACITY: usize = 16;
const WS_QUEUE_CAPACITY: usize = 64;

const UPGRADE_NONE: u8 = 0;
const UPGRADE_IN_PROGRESS: u8 = 1;
const UPGRADE_SUCCEEDED: u8 = 2;
const UPGRADE_FAILED: u8 = 3;

type ServeBody = BoxBody<Bytes, std::io::Error>;

pub(super) struct CancelOnDrop(Option<CancellationToken>);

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

struct AbortOnDrop(Option<JoinHandle<()>>);

impl AbortOnDrop {
    fn new(handle: JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    fn disarm(&mut self) -> Option<JoinHandle<()>> {
        self.0.take()
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct UpgradeGuard {
    phase: Arc<AtomicU8>,
    conn_cancel: CancellationToken,
    armed: bool,
}

impl UpgradeGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UpgradeGuard {
    fn drop(&mut self) {
        if self.armed {
            self.phase.store(UPGRADE_FAILED, Ordering::Release);
            self.conn_cancel.cancel();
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

    #[cfg(test)]
    fn unfinished_count(&self) -> usize {
        self.inner.lock().map(|g| g.iter().filter(|h| !h.is_finished()).count()).unwrap_or(0)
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

#[path = "http_serve_ws.rs"]
mod ws;
pub use ws::ServerWs;

struct UpgradeState {
    on_upgrade: Option<OnUpgrade>,
    ws_key: Option<String>,
    resp_tx: Option<oneshot::Sender<hyper::Response<ServeBody>>>,
    conn_permit: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
    upgrade_phase: Arc<AtomicU8>,
    conn_cancel: CancellationToken,
    ws_drained: Arc<(AtomicBool, tokio::sync::Notify)>,
    #[cfg(test)]
    test_hooks: Option<Arc<ws::ServeTestHooks>>,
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
            let (on_upgrade, ws_key, resp_tx, conn_permit, upgrade_phase, conn_cancel, ws_drained) = {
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
                g.upgrade_phase.store(UPGRADE_IN_PROGRESS, Ordering::Release);
                (
                    on_upgrade,
                    ws_key,
                    resp_tx,
                    conn_permit,
                    g.upgrade_phase.clone(),
                    g.conn_cancel.clone(),
                    g.ws_drained.clone(),
                )
            };
            #[cfg(test)]
            let test_hooks = this.upgrade.lock().await.test_hooks.clone();

            let mut upgrade_guard =
                UpgradeGuard { phase: upgrade_phase.clone(), conn_cancel: conn_cancel.clone(), armed: true };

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

            upgrade_phase.store(UPGRADE_SUCCEEDED, Ordering::Release);
            upgrade_guard.disarm();
            let ws = WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None).await;
            let ud = lua.create_userdata(ServerWs::from_stream(
                ws,
                this.cancel.clone(),
                Arc::new(CancelOnDrop::new(conn_cancel)),
                &this.tasks,
                conn_permit,
                ws_drained,
                #[cfg(test)]
                test_hooks,
            ))?;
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

async fn send_stream_err(
    tx: &mpsc::Sender<Result<Frame<Bytes>, std::io::Error>>,
    cancel: &CancellationToken,
    msg: String,
) {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {}
        _ = tx.send(Err(std::io::Error::other(msg))) => {}
    }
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
                                        send_stream_err(&tx, &req_cancel, e.to_string()).await;
                                        break;
                                    }
                                },
                                Ok(other) => {
                                    send_stream_err(
                                        &tx,
                                        &req_cancel,
                                        format!("stream generator yielded unsupported type: {}", other.type_name()),
                                    )
                                    .await;
                                    break;
                                }
                                Err(e) => {
                                    send_stream_err(&tx, &req_cancel, e.to_string()).await;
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
    #[cfg(test)]
    test_hooks: Option<Arc<ws::ServeTestHooks>>,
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

#[derive(Clone)]
struct ConnCtx {
    permit: Arc<tokio::sync::OwnedSemaphorePermit>,
    conn_cancel: CancellationToken,
    upgrade_phase: Arc<AtomicU8>,
}

struct PumpIo<R, W> {
    reader: R,
    writer: W,
}

impl<R: AsyncRead + Unpin, W: Unpin> AsyncRead for PumpIo<R, W> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl<R: Unpin, W: AsyncWrite + Unpin> AsyncWrite for PumpIo<R, W> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

async fn wait_handler_abort(
    shutdown: &CancellationToken,
    req_cancel: &CancellationToken,
    upgrade_phase: &AtomicU8,
    ws_drained: &(AtomicBool, tokio::sync::Notify),
) {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {}
        _ = req_cancel.cancelled() => {
            if upgrade_phase.load(Ordering::Acquire) == UPGRADE_SUCCEEDED {
                loop {
                    let mut notified = std::pin::pin!(ws_drained.1.notified());
                    notified.as_mut().enable();
                    if ws_drained.0.load(Ordering::Acquire) {
                        break;
                    }
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => break,
                        _ = notified => {}
                    }
                }
            }
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
        }
    }
}

fn validate_request_host(headers: &HeaderMap) -> Option<hyper::Response<ServeBody>> {
    let mut host_iter = headers.get_all(http::header::HOST).iter();
    let Some(host_val) = host_iter.next() else {
        return Some(plain_status_response(StatusCode::FORBIDDEN, "missing Host header"));
    };
    if host_iter.next().is_some() {
        return Some(plain_status_response(StatusCode::BAD_REQUEST, "duplicate Host header"));
    }
    let Ok(host_str) = host_val.to_str() else {
        return Some(plain_status_response(StatusCode::FORBIDDEN, "invalid Host header"));
    };
    if !is_valid_loopback_host_header(host_str) {
        return Some(plain_status_response(StatusCode::FORBIDDEN, "forbidden Host header"));
    }
    None
}

fn collect_headers_vec(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut headers_vec: Vec<(String, String)> = Vec::new();
    for (k, v) in headers {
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
    headers_vec
}

async fn handle_http_request(
    mut req: hyper::Request<Incoming>,
    ctx: ServeCtx,
    conn_ctx: ConnCtx,
) -> Result<hyper::Response<ServeBody>, std::convert::Infallible> {
    if let Some(resp) = validate_request_host(req.headers()) {
        return Ok(resp);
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

    let headers_vec = collect_headers_vec(req.headers());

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
    let upgrade_phase = conn_ctx.upgrade_phase;
    let ws_drained = Arc::new((AtomicBool::new(false), tokio::sync::Notify::new()));
    let upgrade_state = Arc::new(AsyncMutex::new(UpgradeState {
        on_upgrade,
        ws_key,
        resp_tx: Some(resp_tx),
        conn_permit: Some(conn_ctx.permit),
        upgrade_phase: upgrade_phase.clone(),
        conn_cancel: conn_ctx.conn_cancel.clone(),
        ws_drained: ws_drained.clone(),
        #[cfg(test)]
        test_hooks: ctx.test_hooks.clone(),
    }));

    let req_cancel = conn_ctx.conn_cancel.child_token();
    let mut cancel_guard = CancelOnDrop::new(req_cancel.clone());
    let body_state = Arc::new(AsyncMutex::new(ReqBodyState {
        incoming: Some(incoming),
        max_body_bytes: ctx.max_body_bytes,
        read_bytes: 0,
    }));
    let req_ud = HttpRequest {
        method,
        path,
        raw_query,
        query,
        headers: headers_vec,
        cancel: req_cancel.clone(),
        tasks: ctx.tasks.clone(),
        body: body_state.clone(),
        upgrade: upgrade_state.clone(),
    };

    let lua_c = ctx.lua.clone();
    let ectx_c = ctx.ectx.clone();
    let handler_c = ctx.handler.clone();
    let tasks_c = ctx.tasks.clone();
    let shutdown_c = ctx.shutdown.clone();
    let handler_handle = tokio::task::spawn_local(async move {
        let cancel_wait = req_cancel.clone();
        let res = tokio::select! {
            biased;
            _ = wait_handler_abort(&shutdown_c, &cancel_wait, &upgrade_phase, &ws_drained) => {
                body_state.lock().await.incoming.take();
                let mut ug = upgrade_state.lock().await;
                ug.conn_permit.take();
                return;
            }
            r = mare_shared::exec_ctx::call_in::<Value>(&lua_c, ectx_c.clone(), handler_c, req_ud) => r,
        };
        body_state.lock().await.incoming.take();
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

async fn serve_stream(stream: TcpStream, ctx: ServeCtx, conn_permit: Arc<tokio::sync::OwnedSemaphorePermit>) {
    let shutdown = ctx.shutdown.clone();
    let conn_cancel = shutdown.child_token();
    let mut conn_guard = CancelOnDrop::new(conn_cancel.clone());
    let upgrade_phase = Arc::new(AtomicU8::new(UPGRADE_NONE));
    let (mut read_half, write_half) = stream.into_split();
    let (duplex_tx, duplex_rx) = tokio::io::duplex(64 * 1024);

    let conn_cancel_pump = conn_cancel.clone();
    let upgrade_phase_pump = upgrade_phase.clone();
    let mut pump_guard = AbortOnDrop::new(tokio::task::spawn_local(async move {
        let mut buf = [0u8; 8192];
        let mut writer = Some(duplex_tx);
        loop {
            let n = tokio::select! {
                biased;
                _ = conn_cancel_pump.cancelled() => break,
                res = read_half.read(&mut buf) => match res {
                    Ok(0) | Err(_) => {
                        if upgrade_phase_pump.load(Ordering::Acquire) != UPGRADE_SUCCEEDED {
                            conn_cancel_pump.cancel();
                        }
                        break;
                    }
                    Ok(n) => n,
                },
            };
            let Some(w_stream) = writer.as_mut() else {
                // Full-duplex stall already dropped the body writer; drain remaining bytes to detect EOF.
                continue;
            };
            let mut written = 0;
            while written < n {
                let stall = tokio::time::sleep(std::time::Duration::from_millis(200));
                tokio::select! {
                    biased;
                    _ = conn_cancel_pump.cancelled() => return,
                    res = w_stream.write(&buf[written..n]) => match res {
                        Ok(0) | Err(_) => return,
                        Ok(w) => written += w,
                    },
                    _ = stall, if upgrade_phase_pump.load(Ordering::Acquire) != UPGRADE_SUCCEEDED => {
                        // Handler is not draining the 64 KiB duplex buffer; drop writer and drain to EOF
                        // so a disconnected client with >64 KiB unread body still cancels req.cancel.
                        writer = None;
                        break;
                    }
                }
            }
        }
    }));

    let tasks_c = ctx.tasks.clone();
    let conn_ctx = ConnCtx { permit: conn_permit, conn_cancel, upgrade_phase: upgrade_phase.clone() };
    #[cfg(test)]
    let write_half = ws::TestWriteHalf {
        inner: write_half,
        hooks: ctx.test_hooks.clone(),
        upgrade_phase: upgrade_phase.clone(),
        upgraded_phase_val: UPGRADE_SUCCEEDED,
    };
    let svc = service_fn(move |req| handle_http_request(req, ctx.clone(), conn_ctx.clone()));
    let io = PumpIo { reader: duplex_rx, writer: write_half };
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
    let phase = upgrade_phase.load(Ordering::Acquire);
    if phase == UPGRADE_IN_PROGRESS || phase == UPGRADE_SUCCEEDED {
        conn_guard.disarm();
        if let Some(handle) = pump_guard.disarm() {
            tasks_c.push(handle);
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
        Some(n) => Ok(Ok(usize::try_from(n).unwrap_or(usize::MAX).min(Semaphore::MAX_PERMITS))),
        None => Ok(Ok(default.min(Semaphore::MAX_PERMITS))),
    }
}

async fn serve_with_binder<F, Fut>(lua: Lua, opts: Table, binder: F) -> mlua::Result<MultiValue>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = Result<(TcpListener, SocketAddr), String>>,
{
    serve_with_binder_and_hooks(
        lua,
        opts,
        binder,
        #[cfg(test)]
        None,
    )
    .await
}

#[cfg(test)]
async fn serve_with_hooks(lua: Lua, opts: Table, hooks: Arc<ws::ServeTestHooks>) -> mlua::Result<MultiValue> {
    serve_with_binder_and_hooks(
        lua,
        opts,
        |host, port| async move {
            let listener = TcpListener::bind((host.as_str(), port))
                .await
                .map_err(|e| format!("cannot listen on {host}:{port}: {e}"))?;
            let local_addr = listener.local_addr().map_err(|e| format!("local_addr: {e}"))?;
            Ok((listener, local_addr))
        },
        Some(hooks),
    )
    .await
}

async fn serve_with_binder_and_hooks<F, Fut>(
    lua: Lua,
    opts: Table,
    binder: F,
    #[cfg(test)] test_hooks: Option<Arc<ws::ServeTestHooks>>,
) -> mlua::Result<MultiValue>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = Result<(TcpListener, SocketAddr), String>>,
{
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

    let (listener, local_addr) = match binder(host, port).await {
        Ok(pair) => pair,
        Err(msg) => return nil_err(&lua, msg),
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
        #[cfg(test)]
        test_hooks,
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

async fn serve(lua: Lua, opts: Table) -> mlua::Result<MultiValue> {
    serve_with_binder(lua, opts, |host, port| async move {
        let listener = TcpListener::bind((host.as_str(), port))
            .await
            .map_err(|e| format!("cannot listen on {host}:{port}: {e}"))?;
        let local_addr = listener.local_addr().map_err(|e| format!("local_addr: {e}"))?;
        Ok((listener, local_addr))
    })
    .await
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
