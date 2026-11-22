//! MCP transport setup (stdio in its own process group, streamable HTTP with headers / bearer /
//! OAuth / a custom CA), stderr tailing, and parallel prefetch of tools / resources / prompts.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use rmcp::ServiceExt;
use rmcp::model::PaginatedRequestParams;
#[allow(deprecated)]
use rmcp::model::Root;
use rmcp::service::{Peer, RoleClient};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::auth::AuthClient;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
};

/// Keep a server's reply to a client response out of the JSON-RPC dispatcher.
/// The guard sits below AuthClient so both authenticated and plain requests use it.
#[derive(Clone)]
struct ReplyGuard(reqwest::Client);

impl StreamableHttpClient for ReplyGuard {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: rmcp::model::ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth: Option<String>,
        headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        if matches!(
            message,
            rmcp::model::ClientJsonRpcMessage::Response(_) | rmcp::model::ClientJsonRpcMessage::Error(_)
        ) {
            self.post_message_with_max_sse_event_size(uri, message, session_id, auth, headers, 0).await
        } else {
            self.0.post_message(uri, message, session_id, auth, headers).await
        }
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: rmcp::model::ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth: Option<String>,
        headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
        max_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        use rmcp::model::ClientJsonRpcMessage;
        if !matches!(message, ClientJsonRpcMessage::Response(_) | ClientJsonRpcMessage::Error(_)) {
            return self
                .0
                .post_message_with_max_sse_event_size(uri, message, session_id, auth, headers, max_size)
                .await;
        }
        let mut request =
            self.0.post(uri.as_ref()).header(reqwest::header::ACCEPT, "application/json, text/event-stream");
        if let Some(auth) = auth {
            request = request.bearer_auth(auth);
        }
        for (name, value) in headers {
            if matches!(name.as_str(), "accept" | "mcp-session-id" | "last-event-id") {
                return Err(StreamableHttpError::ReservedHeaderConflict(name.to_string()));
            }
            request = request.header(name, value);
        }
        if let Some(session_id) = session_id {
            request = request.header("mcp-session-id", session_id.as_ref());
        }
        let response = request.json(&message).send().await.map_err(StreamableHttpError::Client)?;
        match response.status() {
            reqwest::StatusCode::ACCEPTED | reqwest::StatusCode::NO_CONTENT => Ok(StreamableHttpPostResponse::Accepted),
            status => Err(StreamableHttpError::UnexpectedServerResponse(
                format!("MCP reply POST expected 202 or 204, got HTTP {status}").into(),
            )),
        }
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth: Option<String>,
        headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        self.0.delete_session(uri, session_id, auth, headers).await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth: Option<String>,
        headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
    ) -> Result<
        futures_util::stream::BoxStream<'static, Result<sse_stream::Sse, SseError>>,
        StreamableHttpError<Self::Error>,
    > {
        self.0.get_stream(uri, session_id, last_event_id, auth, headers).await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth: Option<String>,
        headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
        max_size: usize,
    ) -> Result<
        futures_util::stream::BoxStream<'static, Result<sse_stream::Sse, SseError>>,
        StreamableHttpError<Self::Error>,
    > {
        self.0.get_stream_with_max_sse_event_size(uri, session_id, last_event_id, auth, headers, max_size).await
    }
}

use super::conn_handler::{Handler, Service, mcp_log};
use crate::platform::{self, ProcessBackend};
use mare_shared::redact::redact_str;

/// tools/list, resources/list, prompts/list: at most this many pages (dsh `PROBE_MAX_PAGES`);
/// a cursor loop ends as truncation, not a hang.
pub(crate) const MAX_PAGES: usize = 16;
/// Startup timeout (initialize + the first listings): default and cap (SPEC §5.2.1).
pub(crate) const DEFAULT_STARTUP: Duration = Duration::from_secs(60);
pub(crate) const MAX_STARTUP: Duration = Duration::from_secs(300);
/// Streamable HTTP initialize retries (Codex `STREAMABLE_HTTP_RETRY_DELAYS_MS`).
const HTTP_RETRY_DELAYS_MS: [u64; 2] = [250, 1_000];
/// stderr lines kept per server (the `/mcp` tail) and the longest line kept.
const STDERR_LINES: usize = 50;
const STDERR_LINE_MAX: usize = 2000;

/// The parsed parts of a connect spec that matter on every (re)connect.
pub(crate) struct Spec {
    pub raw: serde_json::Value,
    pub name: String,
    pub startup: Duration,
}

impl Spec {
    pub(crate) fn parse(raw: serde_json::Value) -> Result<Self, String> {
        let name = raw.get("name").and_then(|v| v.as_str()).unwrap_or("mcp").to_string();
        let startup = raw
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_STARTUP)
            .min(MAX_STARTUP);
        let ty = raw.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ty.eq_ignore_ascii_case("sse") {
            // rmcp 3.9 has no legacy SSE client transport: say so instead of failing quietly
            return Err(
                "the legacy SSE transport isn't supported (rmcp has no SSE client); most servers that document an \
                 SSE endpoint also serve streamable HTTP, commonly at /mcp instead of /sse"
                    .into(),
            );
        }
        if !matches!(ty, "" | "stdio" | "http" | "streamable-http" | "streamable_http") {
            return Err(format!("unknown MCP transport type {ty:?} (stdio, http)"));
        }
        if raw.get("command").and_then(|v| v.as_str()).is_none() && raw.get("url").and_then(|v| v.as_str()).is_none() {
            return Err("an MCP server needs `command` (stdio) or `url` (streamable HTTP)".into());
        }
        Ok(Self { raw, name, startup })
    }
    pub(super) fn str(&self, k: &str) -> Option<String> {
        self.raw.get(k).and_then(|v| v.as_str()).map(str::to_string)
    }
    pub(super) fn strs(&self, k: &str) -> Vec<String> {
        self.raw
            .get(k)
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    }
}

#[allow(deprecated)]
pub(super) fn roots_of(spec: &Spec) -> Vec<Root> {
    spec.strs("roots")
        .into_iter()
        .filter_map(|p| {
            let uri = url::Url::from_directory_path(&p).ok()?.to_string();
            let name = std::path::Path::new(&p).file_name().map(|n| n.to_string_lossy().into_owned());
            serde_json::from_value(serde_json::json!({ "uri": uri, "name": name })).ok()
        })
        .collect()
}

/// Environment values: strings as they are, numbers and booleans converted; anything else is a
/// configuration error (never silently dropped).
pub(crate) fn env_value(k: &str, v: &serde_json::Value) -> Result<String, String> {
    match v {
        serde_json::Value::String(s) => Ok(s.clone()),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::Bool(b) => Ok(b.to_string()),
        other => Err(format!("env.{k} must be a string, number or boolean (got {other})")),
    }
}

/// The child process of a stdio server; its whole process group (Windows: job) ends with it,
/// with the host or with mare ([`crate::trees::Tree`]), whether or not it was closed.
pub(crate) struct ChildProc {
    child: tokio::process::Child,
    tree: crate::trees::Tree,
}

impl ChildProc {
    pub(super) async fn stop(mut self) {
        // Run stop_tree in a detached task so a caller timeout cannot drop `self.tree`
        // mid-sequence (which would SIGKILL + unregister before `end_all_graceful` confirms).
        let handle = tokio::spawn(async move {
            let (_, confirmed) = crate::proc::stop_tree(&mut self.child, self.tree.pid(), Duration::from_secs(1)).await;
            // unconfirmed: keep it registered so shutdown still stops and reports it
            self.tree.settle(confirmed);
        });
        let _ = handle.await;
    }
}

/// Read stderr lines (bounded) into the tail and `mcp.log`.
fn pump_stderr(server: Arc<str>, mut err: tokio::process::ChildStderr, tail: Arc<StdMutex<VecDeque<String>>>) {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 8192];
        let mut line: Vec<u8> = Vec::new();
        let emit = |bytes: &[u8]| {
            let mut s = String::from_utf8_lossy(bytes).trim_end_matches('\r').to_string();
            if s.len() > STDERR_LINE_MAX {
                let mut cut = STDERR_LINE_MAX;
                while !s.is_char_boundary(cut) {
                    cut -= 1;
                }
                s.truncate(cut);
                s.push('…');
            }
            mcp_log(&server, "stderr", &s);
            let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
            t.push_back(redact_str(&s));
            while t.len() > STDERR_LINES {
                t.pop_front();
            }
        };
        loop {
            let n = match err.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &b in &buf[..n] {
                if b == b'\n' {
                    emit(&line);
                    line.clear();
                } else if line.len() < STDERR_LINE_MAX * 2 {
                    line.push(b);
                }
            }
        }
        if !line.is_empty() {
            emit(&line);
        }
    });
}

pub(super) fn is_retryable_http(e: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)HTTP (408|429|5\d\d)\b|status(?:: | code )(408|429|5\d\d)\b|error sending request|connection refused|connection reset")
            .expect("retry pattern")
    });
    RE.is_match(e)
}

pub(super) async fn spawn_stdio(
    spec: &Spec,
    handler: Handler,
    tail: &Arc<StdMutex<VecDeque<String>>>,
    owner: Option<crate::trees::Owner>,
) -> Result<(Service, ChildProc), String> {
    let cmd = spec.str("command").unwrap_or_default();
    let policy = crate::subenv::EnvPolicy { include: spec.strs("env_include"), exclude: spec.strs("env_exclude") };
    let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = crate::subenv::scrubbed_parent_env(&policy);
    if let Some(e) = spec.raw.get("env").and_then(|e| e.as_object()) {
        for (k, v) in e {
            let v = env_value(k, v)?;
            env.retain(|(ek, _)| ek != k.as_str());
            env.push((k.into(), v.into()));
        }
    }
    #[cfg(windows)]
    let program = {
        use std::path::PathBuf;

        // `npx`, `uvx` … are .cmd shims: resolve them like a shell would (Codex program_resolver)
        let path = env.iter().find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("PATH")).map(|(_, v)| v.clone());
        let cwd = spec.str("cwd").map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        which::which_in(&cmd, path, cwd).map(|p| p.into_os_string()).unwrap_or_else(|_| cmd.clone().into())
    };
    #[cfg(not(windows))]
    let program: std::ffi::OsString = cmd.clone().into();
    let mut c = tokio::process::Command::new(program);
    c.args(spec.strs("args"));
    if let Some(cwd) = spec.str("cwd") {
        c.current_dir(cwd);
    }
    c.env_clear();
    c.envs(env);
    c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    c.kill_on_drop(true);
    // its own process group (Windows: job), like every mare.proc child
    <platform::Process as ProcessBackend>::isolate(&mut c);
    let mut child = platform::spawn(&mut c).map_err(|e| format!("starting {cmd}: {e}"))?;
    // registered from the start: an initialize that fails or times out still ends the tree
    let tree = crate::trees::Tree::new(child.id(), owner);
    if let Some(err) = child.stderr.take() {
        pump_stderr(Arc::from(spec.name.as_str()), err, tail.clone());
    }
    let (Some(stdout), Some(stdin)) = (child.stdout.take(), child.stdin.take()) else {
        return Err(format!("starting {cmd}: no stdio pipes"));
    };
    let proc = ChildProc { child, tree };
    let tracker = handler.progress_tracker.clone();
    let transport = super::conn_handler::ProgressTrackingTransport::new(
        rmcp::transport::IntoTransport::into_transport((stdout, stdin)),
        tracker,
    );
    let svc = handler.serve(transport).await.map_err(|e| {
        let tail = tail.lock().unwrap_or_else(|e| e.into_inner());
        let last: Vec<&str> = tail.iter().rev().take(3).rev().map(String::as_str).collect();
        if last.is_empty() { e.to_string() } else { format!("{e} (stderr: {})", last.join(" | ")) }
    })?;
    Ok((svc, proc))
}

async fn http_client(spec: &Spec) -> Result<reqwest::Client, String> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(h) = spec.raw.get("headers").and_then(|h| h.as_object()) {
        for (k, v) in h {
            let val = env_value(k, v).map_err(|_| format!("header {k} must be a string"))?;
            let (Ok(name), Ok(val)) =
                (reqwest::header::HeaderName::from_bytes(k.as_bytes()), reqwest::header::HeaderValue::from_str(&val))
            else {
                return Err(format!("invalid header {k}"));
            };
            headers.insert(name, val);
        }
    }
    // the same client setup as mare.http: proxies, NO_PROXY, system + custom CAs
    let mut b = crate::http::base_builder()?.default_headers(headers);
    if let Some(ca) = spec.raw.get("tls").and_then(|t| t.get("ca_bundle")).and_then(|v| v.as_str()) {
        let pem = std::fs::read(ca).map_err(|e| format!("tls.ca_bundle {ca}: {e}"))?;
        let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| format!("tls.ca_bundle {ca}: {e}"))?;
        if certs.is_empty() {
            return Err(format!("tls.ca_bundle {ca}: no certificates found"));
        }
        for c in certs {
            b = b.add_root_certificate(c);
        }
    }
    crate::http::build_client(b)
}

pub(super) async fn connect_http(spec: &Spec, handler: Handler, deadline: Instant) -> Result<Service, String> {
    let url = spec.str("url").unwrap_or_default();
    crate::http::check_offline_url(&url)?;
    let oauth = spec.raw.get("oauth").filter(|o| !o.is_null() && *o != &serde_json::Value::Bool(false));
    let mut attempt = 0;
    loop {
        let http = http_client(spec).await?;
        let mut cfg = StreamableHttpClientTransportConfig::with_uri(url.clone());
        cfg.reinit_on_expired_session = true; // HTTP 404 on a session: re-initialize (rmcp)
        if let Some(t) = spec.str("bearer_token") {
            cfg = cfg.auth_header(t);
        }
        let res = if let Some(o) = oauth {
            let key = o.get("key").and_then(|k| k.as_str()).unwrap_or(&spec.name).to_string();
            let opts = super::oauth::OAuthOpts::from_json(Some(o));
            let mut m = super::oauth::auth_manager(&url, &key, &opts).await?;
            if !m.initialize_from_store().await.map_err(|e| e.to_string())? {
                return Err(format!("not logged in to this MCP server — run `/mcp login {}`", spec.name));
            }
            let transport = StreamableHttpClientTransport::with_client(AuthClient::new(ReplyGuard(http), m), cfg);
            let tracked = super::conn_handler::ProgressTrackingTransport::new(
                rmcp::transport::IntoTransport::into_transport(transport),
                handler.progress_tracker.clone(),
            );
            handler.clone().serve(tracked).await.map_err(|e| e.to_string())
        } else {
            let transport = StreamableHttpClientTransport::with_client(ReplyGuard(http), cfg);
            let tracked = super::conn_handler::ProgressTrackingTransport::new(
                rmcp::transport::IntoTransport::into_transport(transport),
                handler.progress_tracker.clone(),
            );
            handler.clone().serve(tracked).await.map_err(|e| e.to_string())
        };
        match res {
            Ok(svc) => return Ok(svc),
            Err(e) if is_retryable_http(&e) && attempt < HTTP_RETRY_DELAYS_MS.len() => {
                let delay = Duration::from_millis(HTTP_RETRY_DELAYS_MS[attempt]);
                attempt += 1;
                if Instant::now() + delay >= deadline {
                    return Err(e);
                }
                mcp_log(&spec.name, "warn", &format!("initialize failed ({e}); retrying in {}ms", delay.as_millis()));
                tokio::time::sleep(delay).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Listings of one connection (wire form), fetched in parallel right after initialize.
#[derive(Default, Clone)]
pub(crate) struct Listings {
    pub tools: serde_json::Value,
    pub resources: serde_json::Value,
    pub templates: serde_json::Value,
    pub prompts: serde_json::Value,
    pub truncated: Vec<&'static str>,
    pub tools_generation: u64,
}

macro_rules! list_all {
    ($peer:expr, $method:ident, $field:ident) => {{
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        let mut truncated = false;
        loop {
            let r = $peer
                .$method(Some(PaginatedRequestParams::default().with_cursor(cursor)))
                .await
                .map_err(|e| e.to_string())?;
            out.extend(r.$field);
            pages += 1;
            cursor = r.next_cursor;
            if cursor.is_none() {
                break;
            }
            if pages >= MAX_PAGES {
                truncated = true;
                break;
            }
        }
        Ok::<_, String>((serde_json::to_value(out).unwrap_or_default(), truncated))
    }};
}

async fn list_tools(peer: &Peer<RoleClient>) -> Result<(serde_json::Value, bool), String> {
    list_all!(peer, list_tools, tools)
}

pub(super) async fn prefetch(svc: &Service, server: &str) -> Result<Listings, String> {
    let peer = svc.peer().clone();
    let caps = svc.peer_info().map(|i| serde_json::to_value(&i.capabilities).unwrap_or_default()).unwrap_or_default();
    let has = |k: &str| caps.get(k).is_some_and(|v| !v.is_null());
    let empty = || Ok::<_, String>((serde_json::json!([]), false));
    let (tools, resources, templates, prompts) = tokio::join!(
        async {
            if has("tools") || caps.is_null() || caps.as_object().is_some_and(|o| o.is_empty()) {
                list_tools(&peer).await
            } else {
                empty()
            }
        },
        async { if has("resources") { list_all!(peer, list_resources, resources) } else { empty() } },
        async { if has("resources") { list_all!(peer, list_resource_templates, resource_templates) } else { empty() } },
        async { if has("prompts") { list_all!(peer, list_prompts, prompts) } else { empty() } },
    );
    let (tools, t_trunc) = tools.map_err(|e| format!("tools/list: {e}"))?;
    let mut l = Listings { tools, ..Default::default() };
    if t_trunc {
        l.truncated.push("tools");
    }
    for (kind, r, slot) in [
        ("resources", resources, &mut l.resources),
        ("resource templates", templates, &mut l.templates),
        ("prompts", prompts, &mut l.prompts),
    ] {
        match r {
            Ok((v, trunc)) => {
                *slot = v;
                if trunc {
                    l.truncated.push(kind);
                }
            }
            Err(e) => {
                mcp_log(server, "warn", &format!("{kind}/list: {e}"));
                *slot = serde_json::json!([]);
            }
        }
    }
    for kind in &l.truncated {
        mcp_log(server, "warn", &format!("{kind}: stopped after {MAX_PAGES} pages"));
    }
    Ok(l)
}
