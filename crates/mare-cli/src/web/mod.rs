//! Host-level HTTP/WebSocket listener (`WEB2`, `WEB3`, `WEB4`, `SPEC §5.13` & `§5.13.1`).
//!
//! Runs on the `HostManager` / `RpcRuntime` LocalSet, independent of any single session Lua VM,
//! reuses `mare_binding::http_serve::host_transport` auth/Host/Origin/cookie/rate-limit/accept
//! primitives, serves dynamic `webserver` routes and `web = { dir }` static assets, and bridges
//! WebSocket connections into `rpc::serve::serve_with_io`.

mod tls;
mod ws_rpc;

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use mare_binding::http_serve::host_transport::{
    AuthOutcome, AuthState, ServeBody, TokenSource, accept_backoff_wait, acquire_permit, empty_body, full_body,
    is_loopback_host, is_loopback_ip, is_valid_loopback_host_header, is_websocket_upgrade_request,
    next_listener_cookie_name, parse_trusted_hosts, plain_status_response, validate_request_host,
    validate_request_origin,
};
use mare_host::{AssetResolve, WebListenerInfo, WebRouteRequest};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;

use crate::rpc::RpcRuntime;
use crate::rpc::serve::MAX_LINE;

const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_CONNECTIONS: usize = 256;
const DEFAULT_HEADER_READ_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_WS_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_WS_PING_INTERVAL_MS: u64 = 15_000;
const DEFAULT_WS_PONG_TIMEOUT_MS: u64 = 10_000;
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Handle to the running host-level webserver listener.
pub(crate) struct HostWebServer {
    pub addr: SocketAddr,
    pub tls: bool,
    shutdown: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
    rpc: Rc<RpcRuntime>,
}

impl HostWebServer {
    pub(crate) async fn shutdown(&mut self) {
        self.shutdown.cancel();
        self.rpc.manager.web().set_listener(WebListenerInfo::default());
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

struct WebConfig {
    host: String,
    port: u16,
    token_source: TokenSource,
    trusted_hosts: Vec<(String, Option<u16>)>,
    raw_trusted_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    remote_admin: bool,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    plain_http: bool,
    max_connections: usize,
    header_read_timeout: Duration,
    ws_opts: ws_rpc::WsTransportOptions,
    accept_partial_host_protect: bool,
}

#[derive(Clone)]
struct ServerCtx {
    rpc: Rc<RpcRuntime>,
    auth: Arc<AuthState>,
    trusted_hosts: Arc<Vec<(String, Option<u16>)>>,
    allowed_origins: Arc<Vec<String>>,
    remote_admin: bool,
    is_loopback_bind: bool,
    has_tls: bool,
    ws_opts: ws_rpc::WsTransportOptions,
    shutdown: CancellationToken,
}

/// Whether the effective config or CLI flags request starting the host webserver.
pub(crate) fn should_start_webserver(config: &serde_json::Value, cli_web: bool, cli_listen: Option<&str>) -> bool {
    cli_web
        || cli_listen.is_some()
        || config.get("webserver").and_then(|w| w.get("enabled")).and_then(|v| v.as_bool()) == Some(true)
}

fn parse_listen_override(raw: &str) -> Result<(String, u16), String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or_else(|| format!("invalid --web-listen `{raw}`"))?;
        let port = after
            .strip_prefix(':')
            .ok_or_else(|| format!("invalid --web-listen `{raw}`: missing :PORT"))?
            .parse::<u16>()
            .map_err(|_| format!("invalid port in --web-listen `{raw}`"))?;
        return Ok((host.to_string(), port));
    }
    let (host, port_str) =
        trimmed.rsplit_once(':').ok_or_else(|| format!("invalid --web-listen `{raw}`: expected HOST:PORT"))?;
    if host.contains(':') {
        return Err(format!("invalid --web-listen `{raw}`: wrap IPv6 hosts in [...]"));
    }
    let port = port_str.parse::<u16>().map_err(|_| format!("invalid port in --web-listen `{raw}`"))?;
    Ok((host.to_string(), port))
}

fn is_unspecified_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_unspecified(),
        IpAddr::V6(v6) => v6.is_unspecified() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified()),
    }
}

fn is_wildcard_host(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    if h.is_empty() {
        return true;
    }
    matches!(h.parse::<IpAddr>(), Ok(ip) if is_unspecified_ip(ip))
}

fn append_bound_host_trust(
    trusted: &mut Vec<(String, Option<u16>)>,
    local_addr: SocketAddr,
    is_loopback_bind: bool,
    has_tls: bool,
) {
    if is_loopback_bind {
        return;
    }
    let ip_str = local_addr.ip().to_string();
    let port = local_addr.port();
    if !trusted.iter().any(|(h, p)| *h == ip_str && *p == Some(port)) {
        trusted.push((ip_str.clone(), Some(port)));
    }
    let default_port = if has_tls { 443 } else { 80 };
    if port == default_port && !trusted.iter().any(|(h, p)| *h == ip_str && p.is_none()) {
        trusted.push((ip_str, None));
    }
}

fn build_web_config(config: &serde_json::Value, cli_listen: Option<&str>) -> Result<WebConfig, String> {
    let ws = config.get("webserver").and_then(|v| v.as_object());
    let mut host = ws.and_then(|m| m.get("host")).and_then(|v| v.as_str()).unwrap_or("127.0.0.1").to_string();
    let mut port =
        ws.and_then(|m| m.get("port")).and_then(|v| v.as_u64()).and_then(|n| u16::try_from(n).ok()).unwrap_or(0);
    if let Some(raw) = cli_listen {
        let (h, p) = parse_listen_override(raw)?;
        host = h;
        port = p;
    }
    if is_wildcard_host(&host) {
        return Err(format!("webserver.host `{host}` refuses wildcard bind; specify a concrete IP or localhost"));
    }
    let token_source = match ws.and_then(|m| m.get("token")) {
        None | Some(serde_json::Value::Null) => {
            TokenSource::RuntimeFile { path: mare_shared::paths::host_token_file() }
        }
        Some(serde_json::Value::Bool(false)) => {
            return Err("webserver.token = false is refused: host webserver requires token auth (SPEC §5.13)".into());
        }
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => TokenSource::Static(s.trim().to_string()),
        _ => return Err("webserver.token must be a non-empty string".into()),
    };
    let str_vec = |key: &str| -> Vec<String> {
        ws.and_then(|m| m.get(key))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    let raw_trusted_hosts = str_vec("trusted_hosts");
    let trusted_hosts = parse_trusted_hosts(&raw_trusted_hosts)?;
    let allowed_origins = str_vec("allowed_origins");
    let accept_partial = str_vec("accept_partial");
    let mut accept_partial_host_protect = false;
    for cap in &accept_partial {
        let caps = mare_binding::ossandbox::Cap::parse_accept(cap)?;
        if caps.contains(&mare_binding::ossandbox::Cap::FsHostProtect) {
            accept_partial_host_protect = true;
        }
    }
    let remote_admin = ws.and_then(|m| m.get("remote_admin")).and_then(|v| v.as_bool()).unwrap_or(false);
    let plain_http = ws.and_then(|m| m.get("plain_http")).and_then(|v| v.as_bool()).unwrap_or(false);
    let tls_cert =
        ws.and_then(|m| m.get("tls_cert")).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()).map(PathBuf::from);
    let tls_key =
        ws.and_then(|m| m.get("tls_key")).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()).map(PathBuf::from);
    if tls_cert.is_some() != tls_key.is_some() {
        return Err("webserver: tls_cert and tls_key must both be set when configuring TLS".into());
    }
    let u64_opt = |k: &str, default: u64| -> u64 {
        ws.and_then(|m| m.get(k)).and_then(|v| v.as_u64()).filter(|n| *n > 0).unwrap_or(default)
    };
    let max_connections = u64_opt("max_connections", DEFAULT_MAX_CONNECTIONS as u64) as usize;
    let header_read_timeout = Duration::from_millis(u64_opt("header_read_timeout_ms", DEFAULT_HEADER_READ_TIMEOUT_MS));
    let ws_max_message_bytes = u64_opt("ws_max_message_bytes", MAX_LINE as u64) as usize;
    let ws_max_frame_bytes =
        (u64_opt("ws_max_frame_bytes", DEFAULT_WS_MAX_FRAME_BYTES as u64) as usize).min(ws_max_message_bytes);
    let mut ws_config = WebSocketConfig::default();
    ws_config.max_message_size = Some(ws_max_message_bytes);
    ws_config.max_frame_size = Some(ws_max_frame_bytes);
    let ws_opts = ws_rpc::WsTransportOptions {
        ws_config,
        ping_interval: Duration::from_millis(u64_opt("ws_ping_interval_ms", DEFAULT_WS_PING_INTERVAL_MS)),
        pong_timeout: Duration::from_millis(u64_opt("ws_pong_timeout_ms", DEFAULT_WS_PONG_TIMEOUT_MS)),
    };
    Ok(WebConfig {
        host,
        port,
        token_source,
        trusted_hosts,
        raw_trusted_hosts,
        allowed_origins,
        remote_admin,
        tls_cert,
        tls_key,
        plain_http,
        max_connections,
        header_read_timeout,
        ws_opts,
        accept_partial_host_protect,
    })
}

/// Start the host-level HTTP/WebSocket RPC listener on the current `LocalSet`.
pub(crate) async fn start_host_webserver(
    rpc: &Rc<RpcRuntime>,
    config: &serde_json::Value,
    cli_listen: Option<&str>,
) -> Result<HostWebServer, String> {
    let mut cfg = build_web_config(config, cli_listen)?;
    if matches!(cfg.token_source, TokenSource::RuntimeFile { .. }) {
        mare_binding::ossandbox::protected::producer_gate(cfg.accept_partial_host_protect)?;
    }
    let tls_acceptor = match (&cfg.tls_cert, &cfg.tls_key) {
        (Some(cert), Some(key)) => Some(tls::load_tls_acceptor(cert, key)?),
        _ => None,
    };
    let is_loopback_cfg = is_loopback_host(&cfg.host);
    if !is_loopback_cfg && tls_acceptor.is_none() && !cfg.plain_http {
        return Err(format!(
            "refusing unencrypted non-loopback bind on `{}`: configure tls_cert/tls_key (or plain_http = true on encrypted tunnel)",
            cfg.host
        ));
    }

    let listener = TcpListener::bind((cfg.host.as_str(), cfg.port))
        .await
        .map_err(|e| format!("cannot listen on {}:{}: {e}", cfg.host, cfg.port))?;
    let local_addr = listener.local_addr().map_err(|e| format!("local_addr: {e}"))?;
    if is_unspecified_ip(local_addr.ip()) {
        return Err(format!("webserver bound address `{}` resolves to wildcard; refusing", local_addr.ip()));
    }
    let is_loopback_bind = is_loopback_ip(local_addr.ip());
    if !is_loopback_bind && tls_acceptor.is_none() && !cfg.plain_http {
        return Err(format!(
            "refusing unencrypted non-loopback bound address `{}` without tls_cert/tls_key",
            local_addr.ip()
        ));
    }

    let mut auth = AuthState::new(cfg.token_source)?;
    auth.set_cookie_name(next_listener_cookie_name(local_addr.port()));
    let has_tls = tls_acceptor.is_some();
    auth.set_secure_cookie(has_tls);
    append_bound_host_trust(&mut cfg.trusted_hosts, local_addr, is_loopback_bind, has_tls);
    let token_banner = auth.current_token();
    let auth = Arc::new(auth);

    let scheme = if has_tls { "https" } else { "http" };
    let ws_scheme = if has_tls { "wss" } else { "ws" };
    let url = format!("{scheme}://{local_addr}");
    let ws_url = format!("{ws_scheme}://{local_addr}/rpc");
    rpc.manager.web().set_listener(WebListenerInfo {
        running: true,
        url: Some(url.clone()),
        ws_url: Some(ws_url.clone()),
        host: Some(local_addr.ip().to_string()),
        port: Some(local_addr.port()),
        tls: has_tls,
        trusted_hosts: cfg.raw_trusted_hosts.clone(),
    });

    if let Some(tok) = &token_banner {
        eprintln!("mare webserver listening on {url}/?token={tok}");
        eprintln!("  readyz: {url}/readyz");
        eprintln!("  ws rpc: {ws_url}");
    }

    let shutdown = CancellationToken::new();
    let ctx = ServerCtx {
        rpc: rpc.clone(),
        auth,
        trusted_hosts: Arc::new(cfg.trusted_hosts),
        allowed_origins: Arc::new(cfg.allowed_origins),
        remote_admin: cfg.remote_admin,
        is_loopback_bind,
        has_tls,
        ws_opts: cfg.ws_opts,
        shutdown: shutdown.clone(),
    };
    let conn_sem = Arc::new(Semaphore::new(cfg.max_connections));
    let shutdown_loop = shutdown.clone();
    let header_timeout = cfg.header_read_timeout;
    let task = mare_shared::authority::spawn_local(async move {
        let mut accept_backoff = Duration::ZERO;
        loop {
            let Some(permit) = acquire_permit(&conn_sem, &shutdown_loop).await else {
                break;
            };
            let (stream, peer_addr) = tokio::select! {
                _ = shutdown_loop.cancelled() => break,
                res = listener.accept() => match res {
                    Ok(pair) => {
                        accept_backoff = Duration::ZERO;
                        pair
                    }
                    Err(e) => {
                        drop(permit);
                        tracing::warn!("host webserver accept error: {e}");
                        if !accept_backoff_wait(&mut accept_backoff, &shutdown_loop).await {
                            break;
                        }
                        continue;
                    }
                }
            };
            let permit = Arc::new(permit);
            let ctx_conn = ctx.clone();
            let tls_conn = tls_acceptor.clone();
            mare_shared::authority::spawn_local(async move {
                if let Some(acceptor) = tls_conn {
                    let tls_res = tokio::select! {
                        _ = ctx_conn.shutdown.cancelled() => return,
                        res = tokio::time::timeout(header_timeout, acceptor.accept(stream)) => res,
                    };
                    match tls_res {
                        Ok(Ok(tls_stream)) => {
                            serve_http_conn(tls_stream, peer_addr, ctx_conn, header_timeout, permit).await
                        }
                        Ok(Err(e)) => tracing::debug!(remote = %peer_addr, error = %e, "tls handshake failed"),
                        Err(_) => tracing::debug!(remote = %peer_addr, "tls handshake timed out"),
                    }
                } else {
                    serve_http_conn(stream, peer_addr, ctx_conn, header_timeout, permit).await;
                }
            });
        }
    });

    Ok(HostWebServer { addr: local_addr, tls: has_tls, shutdown, task: Some(task), rpc: rpc.clone() })
}

async fn serve_http_conn<S>(
    stream: S,
    peer_addr: SocketAddr,
    ctx: ServerCtx,
    header_timeout: Duration,
    permit: Arc<OwnedSemaphorePermit>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let ctx_svc = ctx.clone();
    let svc = service_fn(move |req: hyper::Request<Incoming>| {
        let ctx = ctx_svc.clone();
        let permit = permit.clone();
        async move { handle_http_request(req, peer_addr, ctx, permit).await }
    });
    let conn = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .serve_connection(TokioIo::new(stream), svc)
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        res = &mut conn => {
            if let Err(e) = res {
                tracing::debug!(remote = %peer_addr, error = %e, "http connection ended");
            }
        }
        _ = ctx.shutdown.cancelled() => {
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, conn).await;
        }
    }
}

type BoxHttpResponse = Box<hyper::Response<ServeBody>>;

fn parse_query_pairs(raw: Option<&str>) -> Vec<(String, String)> {
    raw.map(|q| url::form_urlencoded::parse(q.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
        .unwrap_or_default()
}

fn collect_headers_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            map.entry(k.as_str().to_string())
                .and_modify(|existing| {
                    existing.push_str(", ");
                    existing.push_str(s);
                })
                .or_insert_with(|| s.to_string());
        }
    }
    map
}

async fn read_limited_body(incoming: Incoming, limit: usize) -> Result<String, BoxHttpResponse> {
    let mut body = incoming;
    let mut buf = Vec::new();
    while let Some(res) = body.frame().await {
        let frame =
            res.map_err(|_| Box::new(plain_status_response(StatusCode::BAD_REQUEST, "failed reading request body")))?;
        if let Ok(data) = frame.into_data() {
            if buf.len().saturating_add(data.len()) > limit {
                return Err(Box::new(plain_status_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")));
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn asset_response(resolved: AssetResolve) -> hyper::Response<ServeBody> {
    match resolved {
        AssetResolve::NotMatched | AssetResolve::NotFound => plain_status_response(StatusCode::NOT_FOUND, "not found"),
        AssetResolve::MethodNotAllowed => plain_status_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
        AssetResolve::BadRequest(msg) => plain_status_response(StatusCode::BAD_REQUEST, msg),
        AssetResolve::TooLarge => plain_status_response(StatusCode::PAYLOAD_TOO_LARGE, "asset too large"),
        AssetResolve::File { content_type, bytes, head_only } => {
            let body = if head_only { empty_body() } else { full_body(Bytes::from(bytes)) };
            hyper::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, content_type)
                .header("x-content-type-options", "nosniff")
                .header(http::header::CACHE_CONTROL, "no-store")
                .body(body)
                .unwrap_or_else(|_| plain_status_response(StatusCode::INTERNAL_SERVER_ERROR, "response error"))
        }
    }
}

async fn handle_http_request(
    mut req: hyper::Request<Incoming>,
    peer_addr: SocketAddr,
    ctx: ServerCtx,
    permit: Arc<OwnedSemaphorePermit>,
) -> Result<hyper::Response<ServeBody>, hyper::Error> {
    let path = req.uri().path().to_string();
    let host_header = match validate_request_host(req.headers(), &ctx.trusted_hosts, peer_addr, &path) {
        Ok(h) => h.to_string(),
        Err(resp) => return Ok(*resp),
    };
    let expected_scheme = if ctx.has_tls { "https" } else { "http" };
    if let Some(resp) = validate_request_origin(
        req.headers(),
        &host_header,
        &ctx.allowed_origins,
        peer_addr,
        &path,
        Some(expected_scheme),
    ) {
        return Ok(resp);
    }

    if (*req.method() == Method::GET || *req.method() == Method::HEAD) && (path == "/readyz" || path == "/healthz") {
        let body = if *req.method() == Method::HEAD { empty_body() } else { full_body(r#"{"status":"ready"}"#) };
        return Ok(hyper::Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(http::header::CACHE_CONTROL, "no-store")
            .body(body)
            .unwrap_or_else(|_| plain_status_response(StatusCode::OK, "ready")));
    }

    let query = parse_query_pairs(req.uri().query());
    let is_ws_upgrade = is_websocket_upgrade_request(req.method(), req.headers());
    match ctx.auth.authenticate(req.method(), &path, req.headers(), &query, is_ws_upgrade, peer_addr) {
        AuthOutcome::Allowed => {}
        AuthOutcome::Redirect(resp) | AuthOutcome::Denied(resp) => return Ok(resp),
    }

    if is_ws_upgrade {
        if path != "/rpc" && path != "/" {
            return Ok(plain_status_response(StatusCode::NOT_FOUND, "unknown websocket endpoint"));
        }
        let Some(ws_key) = req.headers().get("sec-websocket-key").and_then(|v| v.to_str().ok()).map(str::to_string)
        else {
            return Ok(plain_status_response(StatusCode::BAD_REQUEST, "missing Sec-WebSocket-Key"));
        };
        let is_local_conn =
            is_loopback_ip(peer_addr.ip()) && is_valid_loopback_host_header(&host_header) && ctx.is_loopback_bind;
        let remote_admin = ctx.remote_admin || is_local_conn;
        let origin = req.headers().get(http::header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_string);
        let on_upgrade = hyper::upgrade::on(&mut req);
        ws_rpc::spawn_ws_rpc(
            ctx.rpc.clone(),
            on_upgrade,
            ctx.ws_opts.clone(),
            remote_admin,
            peer_addr,
            origin,
            ctx.auth.clone(),
            ctx.shutdown.clone(),
            permit,
        );
        let accept = derive_accept_key(ws_key.as_bytes());
        return Ok(hyper::Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(http::header::CONNECTION, "Upgrade")
            .header(http::header::UPGRADE, "websocket")
            .header("sec-websocket-accept", accept)
            .body(empty_body())
            .unwrap_or_else(|_| plain_status_response(StatusCode::INTERNAL_SERVER_ERROR, "upgrade response error")));
    }

    let method = req.method().as_str().to_string();
    if let Some(handler) = ctx.rpc.manager.web().match_route(&method, &path) {
        let headers_map = collect_headers_map(req.headers());
        let query_map: BTreeMap<String, String> = query.into_iter().collect();
        let body = match read_limited_body(req.into_body(), DEFAULT_MAX_BODY_BYTES).await {
            Ok(b) => b,
            Err(resp) => return Ok(*resp),
        };
        let route_req = WebRouteRequest { method, path, query: query_map, headers: headers_map, body };
        return match handler(route_req).await {
            Ok(res) => {
                let status = StatusCode::from_u16(res.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                let mut builder = hyper::Response::builder().status(status);
                for (k, v) in res.headers {
                    if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(&v)) {
                        builder = builder.header(name, val);
                    }
                }
                Ok(builder
                    .body(full_body(res.body))
                    .unwrap_or_else(|_| plain_status_response(StatusCode::INTERNAL_SERVER_ERROR, "invalid response")))
            }
            Err(err) => {
                tracing::warn!(error = %err, "registered webserver route handler failed");
                Ok(plain_status_response(StatusCode::BAD_GATEWAY, "route handler failed"))
            }
        };
    }

    Ok(asset_response(ctx.rpc.manager.web().resolve_asset(&method, &path)))
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use mare_binding::http_serve::host_transport::is_valid_host_header;

    use super::*;

    #[test]
    fn non_loopback_concrete_bind_adds_own_host_header_without_escalating_local_conn() {
        let mut trusted = Vec::new();
        let addr_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)), 8443);
        append_bound_host_trust(&mut trusted, addr_v4, false, true);
        assert!(is_valid_host_header("192.168.1.5:8443", &trusted));
        assert!(!is_valid_host_header("192.168.1.5:9999", &trusted));
        assert!(!is_valid_host_header("evil.example:8443", &trusted));

        let mut trusted_443 = Vec::new();
        let addr_443 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)), 443);
        append_bound_host_trust(&mut trusted_443, addr_443, false, true);
        assert!(is_valid_host_header("192.168.1.5", &trusted_443));

        let mut trusted_v6 = Vec::new();
        let addr_v6 = SocketAddr::new(IpAddr::V6("fd00::1".parse::<Ipv6Addr>().unwrap()), 8443);
        append_bound_host_trust(&mut trusted_v6, addr_v6, false, true);
        assert!(is_valid_host_header("[fd00::1]:8443", &trusted_v6));

        // Concrete non-loopback bind must keep is_loopback_ip(local_addr) == false so is_local_conn stays false.
        assert!(!is_loopback_ip(addr_v4.ip()));
        assert!(!is_valid_loopback_host_header("192.168.1.5:8443"));
    }

    #[test]
    fn wildcard_check_rejects_ipv4_mapped_unspecified_and_headers_join_duplicates() {
        assert!(is_wildcard_host("0.0.0.0"));
        assert!(is_wildcard_host("[::]"));
        assert!(is_wildcard_host("[::ffff:0.0.0.0]"));
        assert!(!is_wildcard_host("127.0.0.1"));

        let mut hm = HeaderMap::new();
        hm.append("x-custom", HeaderValue::from_static("one"));
        hm.append("x-custom", HeaderValue::from_static("two"));
        let collected = collect_headers_map(&hm);
        assert_eq!(collected.get("x-custom").map(String::as_str), Some("one, two"));
    }
}
