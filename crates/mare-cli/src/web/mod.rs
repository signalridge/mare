//! Host-level HTTP/WebSocket listener.
//!
//! Accept, TLS handshake, HTTP/1 framing, auth, and `/healthz` / `/readyz` probes run on
//! `tokio::spawn` `Send` worker tasks, while host-affine operations (`WebRegistry` routes/assets,
//! `mare_binding::blocking::spawn`, and `rpc::serve::serve_with_io`) are dispatched via bounded
//! channels onto the `HostManager` / `RpcRuntime` `LocalSet`.

mod tls;
mod ws_rpc;
#[cfg(test)]
pub(crate) use ws_rpc::{OVERLOAD_CLOSE_TIMEOUT, WS_SEND_TIMEOUT, WS_SHUTDOWN_TIMEOUT};

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use mare_binding::http_serve::host_transport::{
    AuthOutcome, AuthState, ServeBody, TokenSource, accept_backoff_wait, acquire_permit,
    create_websocket_upgrade_response, empty_body, full_body, is_loopback_host, is_loopback_ip,
    is_websocket_upgrade_request, parse_trusted_hosts, plain_status_response, validate_request_host,
    validate_request_origin,
};
use mare_host::{AssetResolve, WebListenerInfo, WebRouteRequest};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;

use crate::rpc::RpcRuntime;
use crate::rpc::serve::MAX_LINE;

const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_CONNECTIONS: usize = 256;
const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_WS_PING_INTERVAL: Duration = Duration::from_secs(15);
const DEFAULT_WS_PONG_TIMEOUT: Duration = Duration::from_secs(10);
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

static NEXT_LISTENER_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WebTokenKind {
    RuntimeFile,
    Static,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WebListenerRecord {
    pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_time: Option<u64>,
    instance_id: u64,
    url: String,
    ws_url: String,
    tls: bool,
    token_source: WebTokenKind,
}

fn display_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified()) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        other => other,
    }
}

fn display_addr(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(display_ip(addr.ip()), addr.port())
}

fn parse_listener_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "/" && !parsed.path().is_empty())
    {
        return None;
    }
    let port = parsed.port_or_known_default().filter(|p| *p != 0)?;
    match parsed.host()? {
        url::Host::Ipv4(v4) => Some(format!("{scheme}://{}", SocketAddr::new(display_ip(IpAddr::V4(v4)), port))),
        url::Host::Ipv6(v6) => Some(format!("{scheme}://{}", SocketAddr::new(display_ip(IpAddr::V6(v6)), port))),
        url::Host::Domain(host) => Some(format!("{scheme}://{host}:{port}")),
    }
}

fn ensure_private_web_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => mare_shared::private::create_dir_all(dir)?,
        Ok(_) => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is not a real directory", dir.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    if mare_shared::private::check(dir).is_err() {
        mare_shared::private::restrict(dir)?;
    }
    Ok(())
}

fn web_listener_record_path(pid: u32, instance_id: u64) -> PathBuf {
    mare_shared::paths::web_listeners_dir().join(format!("{pid}-{instance_id}.json"))
}

fn write_listener_record(path: &Path, record: &WebListenerRecord) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_web_dir(parent)?;
    }
    let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    mare_shared::paths::write_atomic(path, &bytes, mare_shared::paths::WriteMode::Private)
}

fn remove_listener_record(path: &Path, expected_instance_id: u64) {
    let Ok(raw) = std::fs::read_to_string(path) else { return };
    let Ok(rec) = serde_json::from_str::<WebListenerRecord>(&raw) else { return };
    if rec.pid == std::process::id() && rec.instance_id == expected_instance_id {
        let _ = std::fs::remove_file(path);
    }
}

fn scan_live_listener_records() -> Result<Vec<(PathBuf, WebListenerRecord)>, String> {
    let dir = mare_shared::paths::web_listeners_dir();
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(format!("listener directory {} is not a real directory", dir.display()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot stat listener directory {}: {e}", dir.display())),
    }
    let rd = std::fs::read_dir(&dir).map_err(|e| format!("cannot read listener directory {}: {e}", dir.display()))?;
    let mut live = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else { continue };
        let Ok(rec) = serde_json::from_str::<WebListenerRecord>(&raw) else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        if !mare_binding::peers::alive_with_start_time(rec.pid, rec.start_time) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        live.push((path, rec));
    }
    live.sort_by_key(|(_, rec)| (rec.pid, rec.instance_id));
    Ok(live)
}

/// Handle to the running host-level webserver listener.
pub(crate) struct HostWebServer {
    pub addr: SocketAddr,
    pub tls: bool,
    ready: Arc<AtomicBool>,
    shutdown: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
    local_task: Option<tokio::task::JoinHandle<()>>,
    rpc: Rc<RpcRuntime>,
    listener_record: Option<(PathBuf, u64)>,
}

impl HostWebServer {
    pub(crate) fn mark_shutting_down(&self) {
        self.ready.store(false, Ordering::Release);
    }

    pub(crate) async fn shutdown(&mut self) {
        self.ready.store(false, Ordering::Release);
        self.shutdown.cancel();
        self.rpc.manager.web().set_listener(WebListenerInfo::default());
        if let Some((path, instance_id)) = self.listener_record.take() {
            remove_listener_record(&path, instance_id);
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        if let Some(task) = self.local_task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for HostWebServer {
    fn drop(&mut self) {
        self.ready.store(false, Ordering::Release);
        self.shutdown.cancel();
        if let Some((path, instance_id)) = self.listener_record.take() {
            remove_listener_record(&path, instance_id);
        }
    }
}

/// Print the authenticated `?token=` login URL(s) for currently running host webserver listener(s),
/// or exit non-zero when no valid live listener is active.
pub(crate) async fn web_url_cli() -> anyhow::Result<i32> {
    let live = match scan_live_listener_records() {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("mare web url: {msg}");
            return Ok(1);
        }
    };
    if live.is_empty() {
        eprintln!("mare web url: no running host webserver found");
        return Ok(1);
    }

    let needs_runtime_token = live.iter().any(|(_, rec)| rec.token_source == WebTokenKind::RuntimeFile);
    let runtime_token = if needs_runtime_token {
        let token_path = mare_shared::paths::host_token_file();
        match std::fs::read_to_string(&token_path) {
            Ok(raw_tok) if !raw_tok.trim().is_empty() => Some(raw_tok.trim().to_string()),
            Ok(_) => {
                eprintln!("mare web url: host token file {} is empty", token_path.display());
                return Ok(1);
            }
            Err(e) => {
                eprintln!("mare web url: cannot read host token file {}: {e}", token_path.display());
                return Ok(1);
            }
        }
    } else {
        None
    };

    let mut urls = Vec::new();
    let mut static_urls = Vec::new();
    for (path, rec) in live {
        let Some(base) = parse_listener_url(&rec.url) else {
            eprintln!("mare web url: ignoring invalid listener URL in {}", path.display());
            continue;
        };
        match rec.token_source {
            WebTokenKind::Static => {
                static_urls.push(format!("{base}/ui/"));
            }
            WebTokenKind::RuntimeFile => {
                let Some(token) = runtime_token.as_deref() else { continue };
                urls.push(format!("{base}/ui/?token={token}"));
            }
        }
    }

    if !urls.is_empty() {
        for url in urls {
            crate::signals::write_stdout_line(&url)?;
        }
        return Ok(0);
    }
    if !static_urls.is_empty() {
        for url in static_urls {
            eprintln!(
                "mare web url: listener at {url} uses a static webserver.token not stored in the host token file; append ?token=<token>"
            );
        }
        return Ok(1);
    }
    eprintln!("mare web url: no valid running host webserver found");
    Ok(1)
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct WebTransportOverrides {
    pub(crate) max_connections: Option<usize>,
    pub(crate) header_read_timeout: Option<Duration>,
    pub(crate) ws_max_message_bytes: Option<usize>,
    pub(crate) ws_max_frame_bytes: Option<usize>,
    pub(crate) ws_ping_interval: Option<Duration>,
    pub(crate) ws_pong_timeout: Option<Duration>,
}

struct WebConfig {
    host: String,
    port: u16,
    token_source: TokenSource,
    trusted_hosts: Vec<(String, Option<u16>)>,
    raw_trusted_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    plain_http: bool,
    max_connections: usize,
    header_read_timeout: Duration,
    ws_opts: ws_rpc::WsTransportOptions,
    accept_partial_host_protect: bool,
}

#[cfg(test)]
impl WebConfig {
    fn apply_overrides(&mut self, overrides: WebTransportOverrides) {
        if let Some(n) = overrides.max_connections {
            self.max_connections = n;
        }
        if let Some(d) = overrides.header_read_timeout {
            self.header_read_timeout = d;
        }
        if let Some(n) = overrides.ws_max_message_bytes {
            self.ws_opts.ws_config.max_message_size = Some(n);
            self.ws_opts.ws_config.max_frame_size = Some(overrides.ws_max_frame_bytes.unwrap_or(n).min(n));
        } else if let Some(n) = overrides.ws_max_frame_bytes {
            let msg_limit = self.ws_opts.ws_config.max_message_size.unwrap_or(MAX_LINE);
            self.ws_opts.ws_config.max_frame_size = Some(n.min(msg_limit));
        }
        if let Some(d) = overrides.ws_ping_interval {
            self.ws_opts.ping_interval = d;
        }
        if let Some(d) = overrides.ws_pong_timeout {
            self.ws_opts.pong_timeout = d;
        }
    }
}

pub(super) enum LocalWebCmd {
    ServeWs {
        inbound_rx: mpsc::Receiver<crate::rpc::serve::Line>,
        out_tx: mpsc::Sender<crate::rpc::OutLine>,
        writer: tokio::task::JoinHandle<std::io::Result<()>>,
        close_code_hint: Arc<std::sync::atomic::AtomicU16>,
        shutdown: CancellationToken,
        permit: Arc<OwnedSemaphorePermit>,
    },
    HttpRequest {
        req: Box<hyper::Request<Incoming>>,
        query: Vec<(String, String)>,
        header_read_timeout: Duration,
        reply: oneshot::Sender<hyper::Response<ServeBody>>,
    },
}

fn spawn_local_web_dispatcher(
    rpc: Rc<RpcRuntime>,
    mut rx: mpsc::Receiver<LocalWebCmd>,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    mare_shared::txn_scope::spawn_local(async move {
        loop {
            let cmd = tokio::select! {
                _ = shutdown.cancelled() => break,
                cmd = rx.recv() => match cmd {
                    Some(cmd) => cmd,
                    None => break,
                }
            };
            match cmd {
                LocalWebCmd::ServeWs { inbound_rx, out_tx, writer, close_code_hint, shutdown, permit } => {
                    let rpc = rpc.clone();
                    mare_shared::txn_scope::spawn_local(async move {
                        let _permit = permit;
                        let reader = ws_rpc::channel_reader(inbound_rx);
                        let stop = shutdown.cancelled_owned();
                        crate::rpc::serve::serve_with_io(
                            rpc,
                            reader,
                            out_tx,
                            writer,
                            Some(close_code_hint),
                            crate::rpc::Principal::Owner,
                            false,
                            true,
                            None,
                            stop,
                        )
                        .await;
                    });
                }
                LocalWebCmd::HttpRequest { req, query, header_read_timeout, mut reply } => {
                    let rpc = rpc.clone();
                    mare_shared::txn_scope::spawn_local(async move {
                        tokio::select! {
                            _ = reply.closed() => {
                                tracing::debug!("http client disconnected before local route handler completed");
                            }
                            resp = handle_local_http_request(&rpc, *req, query, header_read_timeout) => {
                                let _ = reply.send(resp);
                            }
                        }
                    });
                }
            }
        }
    })
}

#[derive(Clone)]
struct ServerCtx {
    owner_tx: mpsc::Sender<LocalWebCmd>,
    auth: Arc<AuthState>,
    trusted_hosts: Arc<Vec<(String, Option<u16>)>>,
    allowed_origins: Arc<Vec<String>>,
    has_tls: bool,
    header_read_timeout: Duration,
    ws_opts: ws_rpc::WsTransportOptions,
    ready: Arc<AtomicBool>,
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

fn push_trusted_host(trusted: &mut Vec<(String, Option<u16>)>, host: String, port: u16, has_tls: bool) {
    if !trusted.iter().any(|(h, p)| *h == host && *p == Some(port)) {
        trusted.push((host.clone(), Some(port)));
    }
    let default_port = if has_tls { 443 } else { 80 };
    if port == default_port && !trusted.iter().any(|(h, p)| *h == host && p.is_none()) {
        trusted.push((host, None));
    }
}

fn append_bound_host_trust(
    trusted: &mut Vec<(String, Option<u16>)>,
    cfg_host: &str,
    local_addr: SocketAddr,
    is_loopback_bind: bool,
    has_tls: bool,
) {
    let port = local_addr.port();
    if cfg_host.parse::<IpAddr>().is_err() && (!is_loopback_bind || !cfg_host.eq_ignore_ascii_case("localhost")) {
        push_trusted_host(trusted, cfg_host.to_ascii_lowercase(), port, has_tls);
    }
    if is_loopback_bind || local_addr.ip().is_unspecified() {
        return;
    }
    push_trusted_host(trusted, local_addr.ip().to_string(), port, has_tls);
}

fn format_authority(host: &str, port: u16) -> String {
    if host.parse::<Ipv6Addr>().is_ok() { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

fn advertised_endpoint(
    cfg_host: &str,
    local_addr: SocketAddr,
    has_tls: bool,
    configured_trusted_hosts: &[(String, Option<u16>)],
) -> (String, u16, String) {
    let port = local_addr.port();
    if cfg_host.parse::<IpAddr>().is_err() {
        let host = cfg_host.to_string();
        let authority = format_authority(&host, port);
        return (host, port, authority);
    }
    if local_addr.ip().is_unspecified()
        && has_tls
        && let Some((first_host, _)) = configured_trusted_hosts.first()
    {
        let authority = format_authority(first_host, port);
        return (first_host.clone(), port, authority);
    }
    let connect_addr = display_addr(local_addr);
    (connect_addr.ip().to_string(), connect_addr.port(), connect_addr.to_string())
}

fn ensure_non_loopback_transport(
    is_loopback: bool,
    target: &dyn std::fmt::Display,
    has_tls: bool,
    plain_http: bool,
) -> Result<(), String> {
    if !is_loopback && !has_tls && !plain_http {
        return Err(format!(
            "refusing unencrypted non-loopback bind on `{target}`: configure tls_cert/tls_key or set plain_http = true"
        ));
    }
    Ok(())
}

fn normalize_bind_host(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let host = if trimmed == "*" {
        "0.0.0.0"
    } else if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        inner
    } else {
        trimmed
    };
    if host.is_empty() {
        return Err("webserver.host must not be empty".into());
    }
    Ok(host.to_string())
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
    let host = normalize_bind_host(&host)?;
    let token_source = match ws.and_then(|m| m.get("token")) {
        None | Some(serde_json::Value::Null) => {
            TokenSource::RuntimeFile { path: mare_shared::paths::host_token_file() }
        }
        Some(serde_json::Value::Bool(false)) => {
            return Err("webserver.token = false is refused: host webserver requires token auth".into());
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
    let plain_http = ws.and_then(|m| m.get("plain_http")).and_then(|v| v.as_bool()).unwrap_or(false);
    let tls_cert =
        ws.and_then(|m| m.get("tls_cert")).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()).map(PathBuf::from);
    let tls_key =
        ws.and_then(|m| m.get("tls_key")).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()).map(PathBuf::from);
    if tls_cert.is_some() != tls_key.is_some() {
        return Err("webserver: tls_cert and tls_key must both be set when configuring TLS".into());
    }
    let mut ws_config = WebSocketConfig::default();
    ws_config.max_message_size = Some(MAX_LINE);
    ws_config.max_frame_size = Some(MAX_LINE);
    let ws_opts = ws_rpc::WsTransportOptions {
        ws_config,
        ping_interval: DEFAULT_WS_PING_INTERVAL,
        pong_timeout: DEFAULT_WS_PONG_TIMEOUT,
    };
    Ok(WebConfig {
        host,
        port,
        token_source,
        trusted_hosts,
        raw_trusted_hosts,
        allowed_origins,
        tls_cert,
        tls_key,
        plain_http,
        max_connections: DEFAULT_MAX_CONNECTIONS,
        header_read_timeout: DEFAULT_HEADER_READ_TIMEOUT,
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
    let cfg = build_web_config(config, cli_listen)?;
    start_host_webserver_with_config(rpc, cfg).await
}

#[cfg(test)]
pub(crate) async fn start_host_webserver_with_overrides(
    rpc: &Rc<RpcRuntime>,
    config: &serde_json::Value,
    cli_listen: Option<&str>,
    overrides: WebTransportOverrides,
) -> Result<HostWebServer, String> {
    let mut cfg = build_web_config(config, cli_listen)?;
    cfg.apply_overrides(overrides);
    start_host_webserver_with_config(rpc, cfg).await
}

async fn start_host_webserver_with_config(rpc: &Rc<RpcRuntime>, mut cfg: WebConfig) -> Result<HostWebServer, String> {
    mare_binding::ossandbox::protected::producer_gate(cfg.accept_partial_host_protect)?;
    let tls_acceptor = match (&cfg.tls_cert, &cfg.tls_key) {
        (Some(cert), Some(key)) => Some(tls::load_tls_acceptor(cert, key)?),
        _ => None,
    };
    ensure_non_loopback_transport(is_loopback_host(&cfg.host), &cfg.host, tls_acceptor.is_some(), cfg.plain_http)?;

    let listener = TcpListener::bind((cfg.host.as_str(), cfg.port))
        .await
        .map_err(|e| format!("cannot listen on {}:{}: {e}", cfg.host, cfg.port))?;
    let local_addr = listener.local_addr().map_err(|e| format!("local_addr: {e}"))?;
    let is_loopback_bind = is_loopback_ip(local_addr.ip());
    ensure_non_loopback_transport(is_loopback_bind, &local_addr, tls_acceptor.is_some(), cfg.plain_http)?;
    if !is_loopback_bind && tls_acceptor.is_none() {
        tracing::warn!(
            target: "mare::web_audit",
            addr = %local_addr,
            "host webserver listening over plain HTTP on a non-loopback address"
        );
    }

    let (token_source_kind, banner_token_path) = match &cfg.token_source {
        TokenSource::RuntimeFile { path } => (WebTokenKind::RuntimeFile, Some(path.clone())),
        _ => (WebTokenKind::Static, None),
    };
    let mut auth = AuthState::new(cfg.token_source)?;
    auth.set_cookie_name(format!("mare_host_session_{}", local_addr.port()));
    auth.set_persistent_hmac_cookies(true);
    let has_tls = tls_acceptor.is_some();
    auth.set_secure_cookie(has_tls);
    let (adv_host, adv_port, adv_authority) = advertised_endpoint(&cfg.host, local_addr, has_tls, &cfg.trusted_hosts);
    append_bound_host_trust(&mut cfg.trusted_hosts, &cfg.host, local_addr, is_loopback_bind, has_tls);
    let auth = Arc::new(auth);

    let scheme = if has_tls { "https" } else { "http" };
    let ws_scheme = if has_tls { "wss" } else { "ws" };
    let url = format!("{scheme}://{adv_authority}");
    let ws_url = format!("{ws_scheme}://{adv_authority}/rpc");
    rpc.manager.web().set_listener(WebListenerInfo {
        running: true,
        url: Some(url.clone()),
        ws_url: Some(ws_url.clone()),
        host: Some(adv_host),
        port: Some(adv_port),
        tls: has_tls,
        is_loopback: is_loopback_bind,
        trusted_hosts: cfg.raw_trusted_hosts.clone(),
    });

    let instance_id = NEXT_LISTENER_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let record_path = web_listener_record_path(pid, instance_id);
    let record = WebListenerRecord {
        pid,
        start_time: mare_binding::peers::start_time(pid),
        instance_id,
        url: url.clone(),
        ws_url: ws_url.clone(),
        tls: has_tls,
        token_source: token_source_kind,
    };
    let listener_record = match write_listener_record(&record_path, &record) {
        Ok(()) => Some((record_path, instance_id)),
        Err(e) => {
            tracing::warn!(error = %e, path = %record_path.display(), "failed to write host webserver listener metadata");
            None
        }
    };

    eprintln!("mare webserver listening on {url}");
    let web_reg = rpc.manager.web();
    if web_reg.has_ui_path_mount() {
        eprintln!("  web ui: {url}/ui/");
    } else if web_reg.has_root_mount() {
        eprintln!("  web ui: {url}/");
    } else if web_reg.has_ui_mount() {
        eprintln!("  web ui: {url}/ui/");
    } else {
        eprintln!("  web ui: not installed ({url}/ui/ shows setup instructions)");
    }
    eprintln!("  readyz: {url}/readyz");
    eprintln!("  ws rpc: {ws_url}");
    match &banner_token_path {
        Some(path) => {
            eprintln!("  auth: token file {} (run `mare web url` for login URL)", path.display());
        }
        None => {
            eprintln!("  auth: configured static token");
        }
    }

    let shutdown = CancellationToken::new();
    let ready = Arc::new(AtomicBool::new(true));
    let (owner_tx, local_rx) = mpsc::channel(cfg.max_connections.max(64));
    let local_task = spawn_local_web_dispatcher(rpc.clone(), local_rx, shutdown.clone());
    let ctx = ServerCtx {
        owner_tx,
        auth,
        trusted_hosts: Arc::new(cfg.trusted_hosts),
        allowed_origins: Arc::new(cfg.allowed_origins),
        has_tls,
        header_read_timeout: cfg.header_read_timeout,
        ws_opts: cfg.ws_opts,
        ready: ready.clone(),
        shutdown: shutdown.clone(),
    };
    let conn_sem = Arc::new(Semaphore::new(cfg.max_connections));
    let shutdown_loop = shutdown.clone();
    let header_timeout = cfg.header_read_timeout;
    let task = tokio::spawn(async move {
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
            tokio::spawn(async move {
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

    Ok(HostWebServer {
        addr: local_addr,
        tls: has_tls,
        ready,
        shutdown,
        task: Some(task),
        local_task: Some(local_task),
        rpc: rpc.clone(),
        listener_record,
    })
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

#[cfg(test)]
pub(crate) async fn serve_test_http_with_transport<S>(
    stream: S,
    rpc: Rc<RpcRuntime>,
    token: &str,
    bind_addr: SocketAddr,
    peer_addr: SocketAddr,
    is_loopback_bind: bool,
    has_tls: bool,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut auth = AuthState::new(TokenSource::Static(token.to_string())).unwrap();
    auth.set_cookie_name(format!("mare_host_session_{}", bind_addr.port()));
    auth.set_persistent_hmac_cookies(true);
    auth.set_secure_cookie(has_tls);
    let mut trusted = Vec::new();
    append_bound_host_trust(&mut trusted, &bind_addr.ip().to_string(), bind_addr, is_loopback_bind, has_tls);
    let shutdown = CancellationToken::new();
    let (owner_tx, local_rx) = mpsc::channel(16);
    let local_task = spawn_local_web_dispatcher(rpc, local_rx, shutdown.clone());
    let ctx = ServerCtx {
        owner_tx,
        auth: Arc::new(auth),
        trusted_hosts: Arc::new(trusted),
        allowed_origins: Arc::new(Vec::new()),
        has_tls,
        header_read_timeout: Duration::from_secs(5),
        ws_opts: ws_rpc::WsTransportOptions {
            ws_config: WebSocketConfig::default(),
            ping_interval: Duration::from_secs(15),
            pong_timeout: Duration::from_secs(10),
        },
        ready: Arc::new(AtomicBool::new(true)),
        shutdown: shutdown.clone(),
    };
    let sem = Arc::new(Semaphore::new(8));
    let permit = sem.acquire_owned().await.unwrap();
    serve_http_conn(stream, peer_addr, ctx, Duration::from_secs(5), Arc::new(permit)).await;
    shutdown.cancel();
    let _ = local_task.await;
}

type BoxHttpResponse = Box<hyper::Response<ServeBody>>;

fn parse_query_pairs(raw: Option<&str>) -> Vec<(String, String)> {
    raw.map(|q| url::form_urlencoded::parse(q.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
        .unwrap_or_default()
}

fn collect_headers_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in headers {
        let name = k.as_str();
        if matches!(name, "authorization" | "proxy-authorization" | "x-mare-token" | "cookie") {
            continue;
        }
        if let Ok(s) = v.to_str() {
            map.entry(name.to_string())
                .and_modify(|existing| {
                    existing.push_str(", ");
                    existing.push_str(s);
                })
                .or_insert_with(|| s.to_string());
        }
    }
    map
}

async fn read_limited_body(
    incoming: Incoming,
    limit: usize,
    frame_timeout: Duration,
    total_timeout: Duration,
) -> Result<String, BoxHttpResponse> {
    let mut body = incoming;
    let mut buf = Vec::new();
    let total_deadline = tokio::time::Instant::now() + total_timeout;
    loop {
        let remaining = total_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(Box::new(plain_status_response(StatusCode::REQUEST_TIMEOUT, "request body timed out")));
        }
        let step_timeout = frame_timeout.min(remaining);
        let next_frame = match tokio::time::timeout(step_timeout, body.frame()).await {
            Ok(Some(res)) => res,
            Ok(None) => break,
            Err(_) => {
                return Err(Box::new(plain_status_response(StatusCode::REQUEST_TIMEOUT, "request body timed out")));
            }
        };
        let frame = next_frame
            .map_err(|_| Box::new(plain_status_response(StatusCode::BAD_REQUEST, "failed reading request body")))?;
        if let Ok(data) = frame.into_data() {
            if buf.len().saturating_add(data.len()) > limit {
                return Err(Box::new(plain_status_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")));
            }
            buf.extend_from_slice(&data);
        }
    }
    String::from_utf8(buf).map_err(|_| {
        Box::new(no_store_error_response(StatusCode::BAD_REQUEST, "request body must be valid UTF-8", false))
    })
}

fn no_store_error_response(status: StatusCode, msg: &'static str, head_only: bool) -> hyper::Response<ServeBody> {
    let body = if head_only { empty_body() } else { full_body(msg) };
    hyper::Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header("x-content-type-options", "nosniff")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(body)
        .unwrap_or_else(|_| plain_status_response(status, msg))
}

fn strip_weak_etag_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag)
}

fn split_etag_header(raw: &str) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let bytes = raw.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                parts.push(&raw[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&raw[start..]);
    parts.into_iter()
}

const WEB_RECOVERY_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>mare Web UI not installed</title>
<style>
  :root { color-scheme: dark light; font-family: system-ui, -apple-system, sans-serif; }
  body { max-width: 44rem; margin: 4rem auto; padding: 0 1.5rem; line-height: 1.6; }
  code, pre { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 0.92em; }
  pre { padding: 0.9rem 1rem; border-radius: 8px; border: 1px solid color-mix(in srgb, currentColor 18%, transparent); overflow-x: auto; }
  .note { opacity: 0.8; font-size: 0.95em; }
</style>
</head>
<body>
<h1>mare Web UI is not installed</h1>
<p>The host HTTP/WebSocket RPC server is running, but no web UI plugin is currently mounted at <code>/ui/</code> or <code>/</code>.</p>
<p>To install and enable the official browser UI (<code>signalridge/mare-web</code>):</p>
<pre><code>-- ~/.config/mare/init.lua
mare.plugins.add { "signalridge/mare-web" }</code></pre>
<p>Or launch <code>mare --web</code> online without <code>--no-web-ui</code> or <code>MARE_OFFLINE=1</code> to bootstrap it automatically, then run <code>mare web url</code> to open <code>/ui/</code>.</p>
<p class="note">Headless WebSocket RPC remains available at <code>/rpc</code> and health probes at <code>/readyz</code>.</p>
</body>
</html>
"#;

const UI_SHELL_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self' ws: wss:; frame-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'self'";

fn recovery_html_response(head_only: bool) -> hyper::Response<ServeBody> {
    let body = if head_only { empty_body() } else { full_body(WEB_RECOVERY_HTML) };
    hyper::Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(http::header::CONTENT_LENGTH, WEB_RECOVERY_HTML.len())
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", UI_SHELL_CSP)
        .header("x-frame-options", "SAMEORIGIN")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(body)
        .unwrap_or_else(|_| plain_status_response(StatusCode::OK, "mare Web UI is not installed"))
}

fn redirect_to_path_response(location: &'static str, head_only: bool) -> hyper::Response<ServeBody> {
    let _ = head_only;
    hyper::Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(http::header::LOCATION, location)
        .header("x-content-type-options", "nosniff")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(empty_body())
        .unwrap_or_else(|_| plain_status_response(StatusCode::SEE_OTHER, location))
}

/// RFC 9110 §12.5.3 `Accept-Encoding` negotiation for `gzip` (honoring `q=0` exclusions and `*`).
fn accepts_gzip_encoding(headers: &HeaderMap) -> bool {
    let mut max_gzip_q: Option<f32> = None;
    let mut max_wild_q: Option<f32> = None;
    for val in headers.get_all(http::header::ACCEPT_ENCODING) {
        let Ok(raw) = val.to_str() else { continue };
        for token in raw.split(',') {
            let mut parts = token.trim().split(';');
            let coding = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if coding.is_empty() {
                continue;
            }
            let mut q_val: Option<f32> = Some(1.0);
            for param in parts {
                let p = param.trim().to_ascii_lowercase();
                if let Some(q_raw) = p.strip_prefix("q=") {
                    q_val = q_raw.trim().parse::<f32>().ok().filter(|q| q.is_finite() && (0.0..=1.0).contains(q));
                }
            }
            let Some(q) = q_val else { continue };
            match coding.as_str() {
                "gzip" | "x-gzip" => max_gzip_q = Some(max_gzip_q.map_or(q, |cur| cur.max(q))),
                "*" => max_wild_q = Some(max_wild_q.map_or(q, |cur| cur.max(q))),
                _ => {}
            }
        }
    }
    max_gzip_q.or(max_wild_q).is_some_and(|q| q > 0.0)
}

/// RFC 9110 §13.1.2: `If-None-Match` uses weak ETag comparison (`W/` ignored).
fn if_none_match_str_matches(raw_values: &[String], etag: &str) -> bool {
    let server_opaque = strip_weak_etag_prefix(etag);
    raw_values.iter().any(|raw| {
        split_etag_header(raw).any(|candidate| {
            let trimmed = candidate.trim();
            !trimmed.is_empty() && (trimmed == "*" || strip_weak_etag_prefix(trimmed) == server_opaque)
        })
    })
}

/// RFC 9110 §13.1.2: `If-None-Match` weak comparison, returning `Some(true)` if a matched tag was `W/`.
fn if_none_match_matches_with_weak(headers: &HeaderMap, etag: &str) -> Option<bool> {
    let server_opaque = strip_weak_etag_prefix(etag);
    let mut matched = false;
    let mut matched_weak = false;
    for val in headers.get_all(http::header::IF_NONE_MATCH) {
        let Ok(raw) = val.to_str() else { continue };
        for candidate in split_etag_header(raw) {
            let trimmed = candidate.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "*" || strip_weak_etag_prefix(trimmed) == server_opaque {
                matched = true;
                if trimmed.starts_with("W/") {
                    matched_weak = true;
                }
            }
        }
    }
    matched.then_some(matched_weak)
}

fn apply_document_security_headers(
    builder: http::response::Builder,
    is_panel_entry: bool,
    content_type: &str,
) -> http::response::Builder {
    if is_panel_entry {
        builder
            .header("content-security-policy", "sandbox allow-scripts; frame-ancestors 'self'")
            .header("x-frame-options", "SAMEORIGIN")
    } else if content_type.starts_with("text/html") {
        builder.header("content-security-policy", UI_SHELL_CSP).header("x-frame-options", "SAMEORIGIN")
    } else {
        builder
    }
}

#[allow(clippy::too_many_arguments)]
fn asset_response(
    resolved: AssetResolve,
    gzip_cached: Option<bool>,
    req_headers: &HeaderMap,
    head_only_req: bool,
    is_get_or_head: bool,
    req_path: &str,
    rpc: &Rc<RpcRuntime>,
) -> hyper::Response<ServeBody> {
    match resolved {
        AssetResolve::NotMatched => {
            if is_get_or_head {
                if req_path == "/" && rpc.manager.web().has_ui_path_mount() {
                    return redirect_to_path_response("/ui/", head_only_req);
                }
                if !rpc.manager.web().has_ui_mount() && (req_path == "/" || req_path == "/ui" || req_path == "/ui/") {
                    return recovery_html_response(head_only_req);
                }
            }
            no_store_error_response(StatusCode::NOT_FOUND, "not found", head_only_req)
        }
        AssetResolve::NotFound => no_store_error_response(StatusCode::NOT_FOUND, "not found", head_only_req),
        AssetResolve::MethodNotAllowed => {
            no_store_error_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed", head_only_req)
        }
        AssetResolve::BadRequest(msg) => no_store_error_response(StatusCode::BAD_REQUEST, msg, head_only_req),
        AssetResolve::TooLarge => {
            no_store_error_response(StatusCode::PAYLOAD_TOO_LARGE, "asset too large", head_only_req)
        }
        AssetResolve::File {
            content_type,
            content_length,
            etag,
            dist_digest,
            cache_control,
            is_panel_entry,
            bytes,
            content_encoding,
            head_only,
        } => {
            let is_negotiable = mare_host::web_assets::is_compressible_content_type(content_type)
                && content_length >= mare_host::web_assets::GZIP_MIN_BODY_BYTES as u64;
            let client_accepts_gzip = !head_only && accepts_gzip_encoding(req_headers);
            if let Some(inm_was_weak) = if_none_match_matches_with_weak(req_headers, &etag) {
                let use_weak_etag = is_negotiable
                    && client_accepts_gzip
                    && match gzip_cached {
                        Some(compressed) => compressed,
                        None => inm_was_weak,
                    };
                let mut builder = hyper::Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header("x-content-type-options", "nosniff")
                    .header(http::header::CACHE_CONTROL, cache_control)
                    .header(http::header::ETAG, if use_weak_etag { format!("W/{etag}") } else { etag });
                if is_negotiable {
                    builder = builder.header(http::header::VARY, "Accept-Encoding");
                }
                builder = apply_document_security_headers(builder, is_panel_entry, content_type);
                if let Some(dd) = &dist_digest {
                    builder = builder.header("mare-dist-digest", dd);
                }
                return builder.body(empty_body()).unwrap_or_else(|_| {
                    no_store_error_response(StatusCode::INTERNAL_SERVER_ERROR, "response error", true)
                });
            }
            let gzip_etag;
            let selected_etag = if is_negotiable && client_accepts_gzip && content_encoding == Some("gzip") {
                gzip_etag = format!("W/{etag}");
                gzip_etag.as_str()
            } else {
                etag.as_str()
            };
            let (body, resp_len) = if head_only {
                (empty_body(), content_length)
            } else if content_encoding.is_some() {
                let len = bytes.len() as u64;
                (full_body(bytes), len)
            } else {
                (full_body(bytes), content_length)
            };
            let mut builder = hyper::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, content_type)
                .header(http::header::CONTENT_LENGTH, resp_len)
                .header("x-content-type-options", "nosniff")
                .header(http::header::CACHE_CONTROL, cache_control)
                .header(http::header::ETAG, selected_etag);
            if is_negotiable {
                builder = builder.header(http::header::VARY, "Accept-Encoding");
            }
            if let Some(encoding) = content_encoding {
                builder = builder.header(http::header::CONTENT_ENCODING, encoding);
            }
            builder = apply_document_security_headers(builder, is_panel_entry, content_type);
            if let Some(dd) = &dist_digest {
                builder = builder.header("mare-dist-digest", dd);
            }
            builder.body(body).unwrap_or_else(|_| {
                no_store_error_response(StatusCode::INTERNAL_SERVER_ERROR, "response error", head_only)
            })
        }
    }
}

#[cfg(test)]
thread_local! {
    static BEFORE_ASSET_READ: std::cell::RefCell<Option<Box<dyn FnOnce() + Send>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn before_next_asset_read(hook: impl FnOnce() + Send + 'static) {
    BEFORE_ASSET_READ.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn take_asset_read_hook() -> Option<Box<dyn FnOnce() + Send>> {
    BEFORE_ASSET_READ.with(|slot| slot.borrow_mut().take())
}

async fn resolve_static_asset(
    rpc: &Rc<RpcRuntime>,
    method: &str,
    path: &str,
    req_headers: &HeaderMap,
) -> (AssetResolve, Option<bool>) {
    match rpc.manager.web().prepare_asset_lookup(method, path) {
        Err(early) => (*early, None),
        Ok(prepared) => {
            let gzip_cached = prepared.gzip_cached();
            let expected_asset_id = prepared.asset_id().to_string();
            let expected_asset_epoch = prepared.asset_epoch().to_string();
            let expected_dist_digest = prepared.dist_digest().map(str::to_string);
            let expected_panel_entries = prepared.panel_entries().clone();
            let inm_values: Vec<String> = req_headers
                .get_all(http::header::IF_NONE_MATCH)
                .iter()
                .filter_map(|v| v.to_str().ok().map(str::to_string))
                .collect();
            let has_inm = !inm_values.is_empty();
            let accept_gzip = method.eq_ignore_ascii_case("GET") && accepts_gzip_encoding(req_headers);
            #[cfg(test)]
            let hook = take_asset_read_hook();
            if let Some(host) = rpc.anchor_host()
                && let Ok(handle) = mare_binding::blocking::spawn(host.lua(), move || {
                    #[cfg(test)]
                    if let Some(hook) = hook {
                        hook();
                    }
                    mare_host::web_registry::resolve_prepared_asset_with(
                        prepared,
                        has_inm,
                        |etag| if_none_match_str_matches(&inm_values, etag),
                        accept_gzip,
                    )
                })
            {
                match handle.await {
                    Ok(res)
                        if rpc.manager.web().asset_still_active(
                            path,
                            &expected_asset_id,
                            &expected_asset_epoch,
                            expected_dist_digest.as_deref(),
                            &expected_panel_entries,
                        ) =>
                    {
                        (res, gzip_cached)
                    }
                    Ok(_) => (AssetResolve::NotMatched, None),
                    Err(_) => (AssetResolve::NotFound, None),
                }
            } else {
                (AssetResolve::NotFound, None)
            }
        }
    }
}

async fn handle_local_http_request(
    rpc: &Rc<RpcRuntime>,
    req: hyper::Request<Incoming>,
    query: Vec<(String, String)>,
    header_read_timeout: Duration,
) -> hyper::Response<ServeBody> {
    let path = req.uri().path().to_string();
    let method = req.method().as_str().to_string();
    let is_reserved_mare = path == mare_shared::web_panel::MARE_RESERVED_NAMESPACE
        || path.starts_with(&format!("{}/", mare_shared::web_panel::MARE_RESERVED_NAMESPACE));
    if !is_reserved_mare && let Some(handler) = rpc.manager.web().match_route(&method, &path) {
        let headers_map = collect_headers_map(req.headers());
        let query_map: BTreeMap<String, String> = query.into_iter().collect();
        let total_timeout = header_read_timeout.saturating_mul(4);
        let body = match read_limited_body(req.into_body(), DEFAULT_MAX_BODY_BYTES, header_read_timeout, total_timeout)
            .await
        {
            Ok(b) => b,
            Err(resp) => return *resp,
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
                builder
                    .body(full_body(res.body))
                    .unwrap_or_else(|_| plain_status_response(StatusCode::INTERNAL_SERVER_ERROR, "invalid response"))
            }
            Err(err) => {
                tracing::warn!(error = %err, "registered webserver route handler failed");
                plain_status_response(StatusCode::BAD_GATEWAY, "route handler failed")
            }
        };
    }

    let head_only_req = req.method() == Method::HEAD;
    let is_get_or_head = head_only_req || req.method() == Method::GET;
    if is_get_or_head
        && (path == "/ui" || path == "/ui/")
        && !rpc.manager.web().has_ui_path_mount()
        && rpc.manager.web().has_root_mount()
    {
        return redirect_to_path_response("/", head_only_req);
    }
    let (resolved, gzip_cached) = resolve_static_asset(rpc, &method, &path, req.headers()).await;
    asset_response(resolved, gzip_cached, req.headers(), head_only_req, is_get_or_head, &path, rpc)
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
    let expected_scheme = ctx.has_tls.then_some("https");
    if let Some(resp) =
        validate_request_origin(req.headers(), &host_header, &ctx.allowed_origins, peer_addr, &path, expected_scheme)
    {
        return Ok(resp);
    }

    if (*req.method() == Method::GET || *req.method() == Method::HEAD) && path == "/healthz" {
        let body = if *req.method() == Method::HEAD { empty_body() } else { full_body(r#"{"status":"alive"}"#) };
        return Ok(hyper::Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(http::header::CACHE_CONTROL, "no-store")
            .body(body)
            .unwrap_or_else(|_| plain_status_response(StatusCode::OK, "alive")));
    }

    if (*req.method() == Method::GET || *req.method() == Method::HEAD) && path == "/readyz" {
        let is_ready = ctx.ready.load(Ordering::Acquire);
        let status = if is_ready { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
        let body = if *req.method() == Method::HEAD {
            empty_body()
        } else if is_ready {
            full_body(r#"{"status":"ready"}"#)
        } else {
            full_body(r#"{"status":"shutting_down"}"#)
        };
        return Ok(hyper::Response::builder()
            .status(status)
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(http::header::CACHE_CONTROL, "no-store")
            .body(body)
            .unwrap_or_else(|_| plain_status_response(status, if is_ready { "ready" } else { "shutting down" })));
    }

    let query = parse_query_pairs(req.uri().query());
    let is_ws_upgrade = is_websocket_upgrade_request(req.method(), req.headers());
    let (auth_outcome, initial_token) =
        ctx.auth.authenticate_with_token(req.method(), &path, req.headers(), &query, is_ws_upgrade, peer_addr);
    match auth_outcome {
        AuthOutcome::Allowed => {}
        AuthOutcome::Redirect(resp) | AuthOutcome::Denied(resp) => return Ok(resp),
    }

    if is_ws_upgrade {
        if path != "/rpc" && path != "/" {
            return Ok(plain_status_response(StatusCode::NOT_FOUND, "unknown websocket endpoint"));
        }
        let upgrade_resp = match create_websocket_upgrade_response(&req) {
            Ok(resp) => resp,
            Err(resp) => return Ok(resp),
        };
        let origin = req.headers().get(http::header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_string);
        let on_upgrade = hyper::upgrade::on(&mut req);
        ws_rpc::spawn_ws_rpc(
            ctx.owner_tx.clone(),
            on_upgrade,
            ctx.ws_opts.clone(),
            peer_addr,
            origin,
            ctx.auth.clone(),
            initial_token,
            ctx.shutdown.clone(),
            permit,
        );
        return Ok(upgrade_resp.map(|()| empty_body()));
    }

    let head_only_req = *req.method() == Method::HEAD;
    let (reply_tx, reply_rx) = oneshot::channel();
    let cmd = LocalWebCmd::HttpRequest {
        req: Box::new(req),
        query,
        header_read_timeout: ctx.header_read_timeout,
        reply: reply_tx,
    };
    let sent = tokio::select! {
        _ = ctx.shutdown.cancelled() => false,
        res = ctx.owner_tx.send(cmd) => res.is_ok(),
    };
    if !sent {
        return Ok(no_store_error_response(StatusCode::SERVICE_UNAVAILABLE, "server shutting down", head_only_req));
    }
    let resp = tokio::select! {
        _ = ctx.shutdown.cancelled() => {
            no_store_error_response(StatusCode::SERVICE_UNAVAILABLE, "server shutting down", head_only_req)
        }
        res = reply_rx => match res {
            Ok(resp) => resp,
            Err(_) => no_store_error_response(StatusCode::SERVICE_UNAVAILABLE, "server shutting down", head_only_req),
        }
    };
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use mare_binding::http_serve::host_transport::is_valid_host_header;

    use super::*;

    #[test]
    fn non_loopback_concrete_bind_adds_own_host_header() {
        let mut trusted = Vec::new();
        let addr_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)), 8443);
        append_bound_host_trust(&mut trusted, "192.168.1.5", addr_v4, false, true);
        assert!(is_valid_host_header("192.168.1.5:8443", &trusted));
        assert!(!is_valid_host_header("192.168.1.5:9999", &trusted));
        assert!(!is_valid_host_header("evil.example:8443", &trusted));

        let mut trusted_443 = Vec::new();
        let addr_443 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)), 443);
        append_bound_host_trust(&mut trusted_443, "192.168.1.5", addr_443, false, true);
        assert!(is_valid_host_header("192.168.1.5", &trusted_443));

        let mut trusted_v6 = Vec::new();
        let addr_v6 = SocketAddr::new(IpAddr::V6("fd00::1".parse::<Ipv6Addr>().unwrap()), 8443);
        append_bound_host_trust(&mut trusted_v6, "fd00::1", addr_v6, false, true);
        assert!(is_valid_host_header("[fd00::1]:8443", &trusted_v6));

        let mut trusted_named = Vec::new();
        append_bound_host_trust(&mut trusted_named, "Mare.Example", addr_443, false, true);
        assert!(is_valid_host_header("mare.example", &trusted_named));
        assert!(is_valid_host_header("mare.example:443", &trusted_named));

        assert!(!is_loopback_ip(addr_v4.ip()));
    }

    #[test]
    fn advertised_endpoint_and_post_bind_guard() {
        let addr_lan = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)), 8443);
        assert_eq!(
            advertised_endpoint("mare.example", addr_lan, true, &[]),
            ("mare.example".into(), 8443, "mare.example:8443".into())
        );

        let wildcard = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8443);
        assert_eq!(
            advertised_endpoint("0.0.0.0", wildcard, true, &[("san.example".into(), None)]),
            ("san.example".into(), 8443, "san.example:8443".into())
        );
        assert_eq!(
            advertised_endpoint("0.0.0.0", wildcard, false, &[("san.example".into(), None)]),
            ("127.0.0.1".into(), 8443, "127.0.0.1:8443".into())
        );

        let post_err = ensure_non_loopback_transport(false, &addr_lan, false, false).unwrap_err();
        assert!(post_err.contains("refusing unencrypted non-loopback bind"), "{post_err}");
        assert!(ensure_non_loopback_transport(false, &addr_lan, true, false).is_ok());
        assert!(ensure_non_loopback_transport(false, &addr_lan, false, true).is_ok());
        assert!(ensure_non_loopback_transport(true, &addr_lan, false, false).is_ok());
    }

    #[test]
    fn bind_host_normalization_and_headers_join_duplicates() {
        assert_eq!(normalize_bind_host("*").as_deref(), Ok("0.0.0.0"));
        assert_eq!(normalize_bind_host("[::]").as_deref(), Ok("::"));
        assert_eq!(normalize_bind_host("0.0.0.0").as_deref(), Ok("0.0.0.0"));
        assert_eq!(normalize_bind_host("127.0.0.1").as_deref(), Ok("127.0.0.1"));
        assert!(normalize_bind_host("   ").is_err());

        let mut hm = HeaderMap::new();
        hm.append("x-custom", HeaderValue::from_static("one"));
        hm.append("x-custom", HeaderValue::from_static("two"));
        hm.append("authorization", HeaderValue::from_static("Bearer secret"));
        hm.append("x-mare-token", HeaderValue::from_static("tok"));
        hm.append("cookie", HeaderValue::from_static("mare_auth=abc"));
        hm.append("proxy-authorization", HeaderValue::from_static("Basic xyz"));
        let collected = collect_headers_map(&hm);
        assert_eq!(collected.get("x-custom").map(String::as_str), Some("one, two"));
        for stripped in ["authorization", "x-mare-token", "cookie", "proxy-authorization"] {
            assert!(!collected.contains_key(stripped), "header {stripped} must be stripped");
        }
    }

    #[tokio::test]
    async fn slowloris_body_read_times_out_with_408() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let svc = service_fn(|req: hyper::Request<Incoming>| async move {
                let res = match read_limited_body(
                    req.into_body(),
                    DEFAULT_MAX_BODY_BYTES,
                    Duration::from_millis(60),
                    Duration::from_millis(240),
                )
                .await
                {
                    Ok(_) => plain_status_response(StatusCode::OK, "ok"),
                    Err(resp) => *resp,
                };
                Ok::<_, hyper::Error>(res)
            });
            let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"POST /hook HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 100\r\n\r\npartial")
            .await
            .unwrap();
        let mut buf = vec![0u8; 1024];
        let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf)).await.unwrap().unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.starts_with("HTTP/1.1 408"), "slowloris body must return 408: {resp}");
        drop(client);
        let _ = srv.await;
    }

    #[test]
    fn listener_url_parsing_and_wildcard_display() {
        assert_eq!(parse_listener_url("http://127.0.0.1:7432").as_deref(), Some("http://127.0.0.1:7432"));
        assert_eq!(parse_listener_url("http://127.0.0.1:80").as_deref(), Some("http://127.0.0.1:80"));
        assert_eq!(parse_listener_url("https://127.0.0.1:443").as_deref(), Some("https://127.0.0.1:443"));
        assert_eq!(parse_listener_url("http://[::1]:80").as_deref(), Some("http://[::1]:80"));
        assert_eq!(parse_listener_url("https://[::1]:443").as_deref(), Some("https://[::1]:443"));
        assert_eq!(parse_listener_url("http://0.0.0.0:7432").as_deref(), Some("http://127.0.0.1:7432"));
        assert_eq!(parse_listener_url("http://[::]:7432").as_deref(), Some("http://[::1]:7432"));
        assert_eq!(parse_listener_url("http://mybox.example:7432").as_deref(), Some("http://mybox.example:7432"));
        assert_eq!(parse_listener_url("http://127.0.0.1:0"), None);
        assert_eq!(parse_listener_url("http://[fe80::1%eth0]:7432"), None);
        assert_eq!(parse_listener_url("http://evil.example/steal"), None);
        assert_eq!(parse_listener_url("ftp://127.0.0.1:7432"), None);
    }
}
