//! One MCP server connection: transport setup (stdio in its own process group, streamable HTTP
//! with headers / bearer / OAuth / a custom CA), the client handler (roots, elicitation,
//! list-changed and logging notifications), parallel prefetch of tools / resources / prompts
//! within the startup timeout, and reconnecting when the connection is gone.
//!
//! After Codex `codex-rs/rmcp-client/src/rmcp_client.rs` and `streamable_http_retry.rs`
//! (Apache-2.0 — see THIRD_PARTY_NOTICES.md): HTTP initialize retries on transient statuses with
//! the same delays (250 ms, 1 s), and rmcp's response cache is disabled so a refreshed list is
//! really fetched again. Page cap and list budget after dsh `mcp-client/src/probe.ts` (MIT).

// roots and logging are SEP-2577-deprecated in rmcp but still what servers speak today
#![allow(deprecated)]

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use rmcp::ErrorData as McpError;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, ClientCapabilities, ClientConfig, ClientRequest, ElicitRequestParams,
    ElicitResult, Implementation, ListRootsResult, LoggingMessageNotificationParam, PaginatedRequestParams,
    ProgressNotificationParam, ProgressToken, Root, ServerResult,
};
use rmcp::service::{
    ClientCacheConfig, NotificationContext, Peer, PeerRequestOptions, RequestContext, RoleClient, RunningService,
    ServiceExt,
};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::auth::AuthClient;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientHandler, model::CancelledNotificationParam};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::platform::{self, ProcessBackend};
use mare_shared::redact::redact_str;

/// tools/list, resources/list, prompts/list: at most this many pages (dsh `PROBE_MAX_PAGES`);
/// a cursor loop ends as truncation, not a hang.
pub(crate) const MAX_PAGES: usize = 16;
/// Startup timeout (initialize + the first listings): default and cap (SPEC §5.2.1).
pub(crate) const DEFAULT_STARTUP: Duration = Duration::from_secs(60);
pub(crate) const MAX_STARTUP: Duration = Duration::from_secs(300);
/// list_changed notifications are coalesced over this window (SPEC §5.2.1, after Cursor).
pub(crate) const DEBOUNCE: Duration = Duration::from_millis(300);
/// Bounded per-connection progress fanout; lagging calls fail rather than missing progress.
const PROGRESS_CAPACITY: usize = 4096;
/// Cancel notifications are best effort; a stalled transport must not retain a task forever.
const CANCEL_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Streamable HTTP initialize retries (Codex `STREAMABLE_HTTP_RETRY_DELAYS_MS`).
const HTTP_RETRY_DELAYS_MS: [u64; 2] = [250, 1_000];
/// stderr lines kept per server (the `/mcp` tail) and the longest line kept.
const STDERR_LINES: usize = 50;
const STDERR_LINE_MAX: usize = 2000;
/// `mcp.log` moves to `mcp.log.1` past this size (pi `mcp.log`).
const LOG_MAX: u64 = 5 * 1024 * 1024;
/// How long an elicitation may wait for the user.
const ELICIT_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) type Service = RunningService<RoleClient, Handler>;

/// Events for the Lua plugin (`client:next_event()`).
#[derive(Debug)]
pub(crate) enum Event {
    ToolsChanged,
    PromptsChanged,
    ResourcesChanged,
    Reconnected,
    Elicit { id: u64, params: serde_json::Value, cancel: CancellationToken },
}

// ---- mcp.log ------------------------------------------------------------------------------

static LOG_LOCK: StdMutex<()> = StdMutex::new(());

pub(crate) fn log_path() -> PathBuf {
    mare_shared::paths::state_dir().join("mcp.log")
}

/// Append `<time> [<server>] <level>: <message>` (redacted) to `<state>/mcp.log`.
pub(crate) fn mcp_log(server: &str, level: &str, msg: &str) {
    use std::io::Write;
    let _g = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::metadata(&path).map(|m| m.len() > LOG_MAX).unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    if let Ok(mut f) = o.open(&path) {
        let _ = writeln!(f, "{secs} [{server}] {level}: {}", redact_str(msg));
    }
}

// ---- the client handler -------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct Handler {
    server: Arc<str>,
    tx: mpsc::UnboundedSender<Event>,
    pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<serde_json::Value>>>>,
    next_id: Arc<AtomicU64>,
    roots: Arc<Vec<Root>>,
    /// per kind (tools, prompts, resources): bumped on every notification; the debounce task
    /// fires only when no newer one arrived meanwhile
    gens: Arc<[AtomicU64; 3]>,
    dispatch_gate: Arc<Mutex<()>>,
    progress: broadcast::Sender<ProgressToken>,
    human_waits: crate::human_wait::HumanWaits,
    #[cfg(test)]
    notification_seen: Option<mpsc::UnboundedSender<()>>,
    #[cfg(test)]
    progress_seen: Option<mpsc::UnboundedSender<ProgressToken>>,
}

fn client_config() -> ClientConfig {
    // roots (the workspace) and form elicitation; sampling is out of scope (SPEC §5.2.1)
    let caps: ClientCapabilities =
        serde_json::from_value(serde_json::json!({ "roots": {}, "elicitation": { "form": {} } })).unwrap_or_default();
    ClientConfig::new(caps, Implementation::new("mare", env!("CARGO_PKG_VERSION")))
}

impl Handler {
    fn debounced(&self, kind: usize) {
        let g = self.gens[kind].fetch_add(1, Ordering::SeqCst) + 1;
        let gens = self.gens.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(DEBOUNCE).await;
            if gens[kind].load(Ordering::SeqCst) == g {
                let _ = tx.send(match kind {
                    0 => Event::ToolsChanged,
                    1 => Event::PromptsChanged,
                    _ => Event::ResourcesChanged,
                });
            }
        });
    }
}

// Remove the pending answer even when rmcp drops the request handler during teardown.
struct PendingElicitation {
    pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<serde_json::Value>>>>,
    id: u64,
}

impl Drop for PendingElicitation {
    fn drop(&mut self) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
    }
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        client_config()
    }

    async fn list_roots(&self, _context: RequestContext<RoleClient>) -> Result<ListRootsResult, McpError> {
        Ok(ListRootsResult::new(self.roots.as_ref().clone()))
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, McpError> {
        let _wait = self.human_waits.enter();
        let cancelled = context.ct.child_token();
        let _cancel = cancelled.clone().drop_guard();
        let cancel = || serde_json::from_value::<ElicitResult>(serde_json::json!({ "action": "cancel" }));
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
        let _pending = PendingElicitation { pending: self.pending.clone(), id };
        let params = serde_json::to_value(&request).unwrap_or_default();
        if self.tx.send(Event::Elicit { id, params, cancel: cancelled.clone() }).is_err() {
            return cancel().map_err(|e| McpError::internal_error(e.to_string(), None));
        }
        let answer = tokio::select! {
            result = tokio::time::timeout(ELICIT_TIMEOUT, rx) => result,
            _ = cancelled.cancelled() => return cancel().map_err(|e| McpError::internal_error(e.to_string(), None)),
        };
        match answer {
            Ok(Ok(v)) => serde_json::from_value::<ElicitResult>(v)
                .or_else(|_| cancel())
                .map_err(|e| McpError::internal_error(e.to_string(), None)),
            _ => cancel().map_err(|e| McpError::internal_error(e.to_string(), None)),
        }
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        #[cfg(test)]
        if let Some(seen) = &self.notification_seen {
            let _ = seen.send(());
        }
        // Serialize notification invalidation with the final generation check and enqueue.
        let _gate = self.dispatch_gate.lock().await;
        self.debounced(0);
    }
    async fn on_progress(&self, params: ProgressNotificationParam, _context: NotificationContext<RoleClient>) {
        let token = params.progress_token;
        let _ = self.progress.send(token.clone());
        #[cfg(test)]
        if let Some(seen) = &self.progress_seen {
            let _ = seen.send(token);
        }
    }
    async fn on_prompt_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.debounced(1);
    }
    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.debounced(2);
    }
    async fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let v = serde_json::to_value(&params).unwrap_or_default();
        let level = v.get("level").and_then(|l| l.as_str()).unwrap_or("info").to_string();
        let logger = v.get("logger").and_then(|l| l.as_str()).map(|l| format!("{l}: ")).unwrap_or_default();
        let data = match v.get("data") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(d) => d.to_string(),
            None => String::new(),
        };
        mcp_log(&self.server, &level, &format!("{logger}{data}"));
    }
}

// ---- the connection -----------------------------------------------------------------------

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
    fn str(&self, k: &str) -> Option<String> {
        self.raw.get(k).and_then(|v| v.as_str()).map(str::to_string)
    }
    fn strs(&self, k: &str) -> Vec<String> {
        self.raw
            .get(k)
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    }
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
    async fn stop(mut self) {
        crate::proc::stop_tree(&mut self.child, self.tree.pid(), Duration::from_secs(1)).await;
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

fn is_retryable_http(e: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)HTTP (408|429|5\d\d)\b|status(?:: | code )(408|429|5\d\d)\b|error sending request|connection refused|connection reset")
            .expect("retry pattern")
    });
    RE.is_match(e)
}

async fn spawn_stdio(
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
    let mut child = c.spawn().map_err(|e| format!("starting {cmd}: {e}"))?;
    <platform::Process as ProcessBackend>::adopt(&child).map_err(|e| format!("starting {cmd}: {e}"))?;
    // registered from the start: an initialize that fails or times out still ends the tree
    let tree = crate::trees::Tree::new(child.id(), owner);
    if let Some(err) = child.stderr.take() {
        pump_stderr(Arc::from(spec.name.as_str()), err, tail.clone());
    }
    let (Some(stdout), Some(stdin)) = (child.stdout.take(), child.stdin.take()) else {
        return Err(format!("starting {cmd}: no stdio pipes"));
    };
    let proc = ChildProc { child, tree };
    let svc = handler.serve((stdout, stdin)).await.map_err(|e| {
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

async fn connect_http(spec: &Spec, handler: Handler, deadline: Instant) -> Result<Service, String> {
    let url = spec.str("url").unwrap_or_default();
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
            let transport = StreamableHttpClientTransport::with_client(AuthClient::new(http, m), cfg);
            handler.clone().serve(transport).await.map_err(|e| e.to_string())
        } else {
            let transport = StreamableHttpClientTransport::with_client(http, cfg);
            handler.clone().serve(transport).await.map_err(|e| e.to_string())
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

async fn prefetch(svc: &Service, server: &str) -> Result<Listings, String> {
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

struct Conn {
    svc: Option<Service>,
    proc: Option<ChildProc>,
    info: serde_json::Value,
    listings: Listings,
    connects: u64,
}

pub(crate) struct Inner {
    pub spec: Spec,
    conn: Mutex<Conn>,
    tx: mpsc::UnboundedSender<Event>,
    rx: Mutex<mpsc::UnboundedReceiver<Event>>,
    pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<serde_json::Value>>>>,
    next_id: Arc<AtomicU64>,
    gens: Arc<[AtomicU64; 3]>,
    dispatch_gate: Arc<Mutex<()>>,
    progress: broadcast::Sender<ProgressToken>,
    human_waits: crate::human_wait::HumanWaits,
    pub stderr: Arc<StdMutex<VecDeque<String>>>,
    closed: CancellationToken,
    /// the host whose shutdown ends a stdio server's tree
    owner: Option<crate::trees::Owner>,
}

fn roots_of(spec: &Spec) -> Vec<Root> {
    spec.strs("roots")
        .into_iter()
        .filter_map(|p| {
            let uri = url::Url::from_directory_path(&p).ok()?.to_string();
            let name = std::path::Path::new(&p).file_name().map(|n| n.to_string_lossy().into_owned());
            serde_json::from_value(serde_json::json!({ "uri": uri, "name": name })).ok()
        })
        .collect()
}

impl Inner {
    pub(crate) fn new(spec: Spec, owner: Option<crate::trees::Owner>) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let (progress, _) = broadcast::channel(PROGRESS_CAPACITY);
        Arc::new(Self {
            spec,
            conn: Mutex::new(Conn {
                svc: None,
                proc: None,
                info: serde_json::Value::Null,
                listings: Listings::default(),
                connects: 0,
            }),
            tx,
            rx: Mutex::new(rx),
            pending: Default::default(),
            next_id: Arc::new(AtomicU64::new(1)),
            gens: Arc::new([AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]),
            dispatch_gate: Arc::new(Mutex::new(())),
            progress,
            human_waits: Default::default(),
            stderr: Default::default(),
            closed: CancellationToken::new(),
            owner,
        })
    }

    fn handler(&self) -> Handler {
        Handler {
            server: Arc::from(self.spec.name.as_str()),
            tx: self.tx.clone(),
            pending: self.pending.clone(),
            next_id: self.next_id.clone(),
            roots: Arc::new(roots_of(&self.spec)),
            gens: self.gens.clone(),
            dispatch_gate: self.dispatch_gate.clone(),
            progress: self.progress.clone(),
            human_waits: self.human_waits.clone(),
            #[cfg(test)]
            notification_seen: None,
            #[cfg(test)]
            progress_seen: None,
        }
    }

    /// initialize + prefetch, all within the startup timeout
    async fn open(&self, conn: &mut Conn) -> Result<(), String> {
        let deadline = Instant::now() + self.spec.startup;
        let timeout_msg = || format!("MCP server did not initialize within {}ms", self.spec.startup.as_millis());
        let handler = self.handler();
        let fut = async {
            let (svc, proc) = if self.spec.str("command").is_some() {
                let (s, p) = spawn_stdio(&self.spec, handler, &self.stderr, self.owner.clone()).await?;
                (s, Some(p))
            } else {
                (connect_http(&self.spec, handler, deadline).await?, None)
            };
            // rmcp 3 caches list responses and serves stale ones on errors: a refresh must
            // really ask the server (Codex does the same)
            svc.peer().set_response_cache_config(ClientCacheConfig::disabled()).await;
            let generation = self.tools_generation();
            let mut listings = prefetch(&svc, &self.spec.name).await?;
            if self.tools_generation() != generation {
                return Err("MCP tools changed while listing; retry the connection".to_string());
            }
            listings.tools_generation = generation;
            Ok::<_, String>((svc, proc, listings))
        };
        let (svc, proc, listings) = tokio::time::timeout(self.spec.startup, fut).await.map_err(|_| timeout_msg())??;
        conn.info = svc.peer_info().map(|i| serde_json::to_value(i.as_ref()).unwrap_or_default()).unwrap_or_default();
        conn.svc = Some(svc);
        conn.proc = proc;
        conn.listings = listings;
        conn.connects += 1;
        Ok(())
    }

    async fn teardown(conn: &mut Conn) {
        if let Some(mut svc) = conn.svc.take() {
            let _ = svc.close_with_timeout(Duration::from_millis(500)).await;
        }
        if let Some(p) = conn.proc.take() {
            p.stop().await;
        }
    }

    fn alive(conn: &Conn) -> bool {
        conn.svc.as_ref().is_some_and(|s| !s.is_closed() && !s.peer().is_transport_closed())
    }

    /// First connect (errors are the caller's to report).
    pub(crate) async fn start(&self) -> Result<(), String> {
        let mut conn = self.conn.lock().await;
        self.open(&mut conn).await.map_err(|e| redact_str(&e))
    }

    /// The peer of a live connection, reconnecting first when the server went away (stdio
    /// process exited, HTTP session gone and not recoverable).
    pub(crate) async fn peer(&self, allow_reconnect: bool) -> Result<Peer<RoleClient>, String> {
        if self.closed.is_cancelled() {
            return Err("MCP client is closed".into());
        }
        let mut conn = self.conn.lock().await;
        if Self::alive(&conn) {
            return Ok(conn.svc.as_ref().map(|s| s.peer().clone()).expect("alive"));
        }
        if !allow_reconnect {
            return Err("sandbox: MCP reconnect cannot be safely confined with deny_read".into());
        }
        let had = conn.connects > 0;
        Self::teardown(&mut conn).await;
        if had {
            let _gate = self.dispatch_gate.lock().await;
            self.gens[0].fetch_add(1, Ordering::SeqCst);
            mcp_log(&self.spec.name, "info", "connection lost; reconnecting");
        }
        self.open(&mut conn).await.map_err(|e| redact_str(&e))?;
        if had {
            let _ = self.tx.send(Event::Reconnected);
        }
        Ok(conn.svc.as_ref().map(|s| s.peer().clone()).expect("connected"))
    }

    /// `/mcp reconnect`: drop the connection and open a new one.
    pub(crate) async fn reconnect(&self) -> Result<(), String> {
        let mut conn = self.conn.lock().await;
        {
            let _gate = self.dispatch_gate.lock().await;
            self.gens[0].fetch_add(1, Ordering::SeqCst);
        }
        Self::teardown(&mut conn).await;
        self.open(&mut conn).await.map_err(|e| redact_str(&e))?;
        let _ = self.tx.send(Event::Reconnected);
        Ok(())
    }

    pub(crate) async fn close(&self) {
        self.closed.cancel();
        let mut conn = self.conn.lock().await;
        Self::teardown(&mut conn).await;
        for (_, tx) in self.pending.lock().unwrap_or_else(|e| e.into_inner()).drain() {
            let _ = tx.send(serde_json::json!({ "action": "cancel" }));
        }
    }

    pub(crate) async fn status(&self) -> &'static str {
        if self.closed.is_cancelled() {
            return "closed";
        }
        let conn = self.conn.lock().await;
        if Self::alive(&conn) { "connected" } else { "disconnected" }
    }

    pub(crate) async fn info(&self) -> serde_json::Value {
        self.conn.lock().await.info.clone()
    }

    pub(crate) async fn listings(&self) -> Listings {
        self.conn.lock().await.listings.clone()
    }

    /// Changes immediately when a tools/list_changed notification is received, before debounce.
    pub(crate) fn tools_generation(&self) -> u64 {
        self.gens[0].load(Ordering::SeqCst)
    }

    /// List everything again on the live connection (reconnecting first when needed).
    pub(crate) async fn refresh(&self) -> Result<(), String> {
        self.peer(true).await?;
        let mut conn = self.conn.lock().await;
        let Some(svc) = conn.svc.as_ref() else { return Err("MCP server is not connected".into()) };
        let generation = self.tools_generation();
        let mut listings = tokio::time::timeout(self.spec.startup, prefetch(svc, &self.spec.name))
            .await
            .map_err(|_| format!("listing tools did not finish within {}ms", self.spec.startup.as_millis()))??;
        if self.tools_generation() != generation {
            return Err("MCP tools changed while listing; retry the refresh".into());
        }
        listings.tools_generation = generation;
        conn.listings = listings;
        Ok(())
    }

    pub(crate) fn stderr_tail(&self) -> Vec<String> {
        self.stderr.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
    }

    pub(crate) async fn next_event(&self) -> Option<Event> {
        let mut rx = self.rx.lock().await;
        tokio::select! {
            ev = rx.recv() => ev,
            _ = self.closed.cancelled() => None,
        }
    }

    pub(crate) fn respond(&self, id: u64, v: serde_json::Value) -> bool {
        match self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
            Some(tx) => tx.send(v).is_ok(),
            None => false,
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // ChildProc's tree ends the process group
        let conn = self.conn.get_mut();
        conn.svc.take();
        conn.proc.take();
    }
}

/// Sends `notifications/cancelled` when a call is abandoned (the user interrupted, the tool
/// call's task was dropped). Timeouts are cancelled by rmcp itself.
struct CancelGuard {
    peer: Option<Peer<RoleClient>>,
    id: rmcp::model::RequestId,
    reason: &'static str,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        let Some(peer) = self.peer.take() else { return };
        let param = CancelledNotificationParam::new(Some(self.id.clone()), Some(self.reason.into()));
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn(async move {
                let _ = tokio::time::timeout(CANCEL_SEND_TIMEOUT, peer.notify_cancelled(param)).await;
            });
        }
    }
}

/// tools/call with the call timeout; a progress notification resets it (pi `mcp.md:68`), capped
/// at ten times the timeout in active time. Human callback waits pause both budgets.
pub(crate) async fn call_tool(
    peer: Peer<RoleClient>,
    name: String,
    args: serde_json::Map<String, serde_json::Value>,
    timeout: Duration,
    inner: &Inner,
    expected_generation: Option<u64>,
) -> Result<serde_json::Value, String> {
    call_tool_with_before_submit(peer, name, args, timeout, inner, expected_generation, std::future::ready(())).await
}

async fn call_tool_with_before_submit<F: std::future::Future<Output = ()>>(
    peer: Peer<RoleClient>,
    name: String,
    args: serde_json::Map<String, serde_json::Value>,
    timeout: Duration,
    inner: &Inner,
    expected_generation: Option<u64>,
    before_submit: F,
) -> Result<serde_json::Value, String> {
    let params = CallToolRequestParams::new(name.clone()).with_arguments(args);
    // rmcp registers a private progress watcher before awaiting queue capacity and does not
    // clean it if that future is dropped. Track progress ourselves with a bounded receiver.
    let opts = PeerRequestOptions::no_options();
    let gate = inner.dispatch_gate.lock().await;
    if expected_generation.is_some_and(|g| inner.tools_generation() != g) {
        return Err("MCP tool definition changed before dispatch".into());
    }
    let mut progress = inner.progress.subscribe();
    before_submit.await;
    // `send_request_with_option` returns once rmcp enqueues the request, before the response.
    // Its preparation and send may await; hold the same gate as notification invalidation until
    // this submission point, then release it while the tool runs.
    let handle = tokio::time::timeout(
        timeout,
        peer.send_request_with_option(ClientRequest::CallToolRequest(CallToolRequest::new(params)), opts),
    )
    .await
    .map_err(|_| format!("tools/call {name} could not be submitted within {}ms", timeout.as_millis()))?
    .map_err(|e| e.to_string())?;
    drop(gate);
    let mut guard = CancelGuard { peer: Some(peer.clone()), id: handle.id.clone(), reason: "cancelled by the user" };
    let token = handle.progress_token.clone();
    let response = handle.await_response();
    tokio::pin!(response);
    let clock = &inner.human_waits;
    let mut idle_deadline = clock.active_time() + timeout;
    let total_deadline = clock.active_time() + timeout.saturating_mul(10);
    let res = loop {
        tokio::select! {
            biased;
            result = &mut response => break result.map_err(|e| redact_str(&e.to_string())),
            _ = clock.until(idle_deadline) => {
                guard.reason = "tool request timed out";
                return Err(format!("tools/call {name} timed out after {}ms", timeout.as_millis()));
            }
            _ = clock.until(total_deadline) => {
                guard.reason = "tool request exceeded its total timeout";
                return Err(format!("tools/call {name} exceeded its total timeout after {}ms", timeout.saturating_mul(10).as_millis()));
            }
            event = progress.recv() => match event {
                Ok(progress_token) if progress_token == token => idle_deadline = clock.active_time() + timeout,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    guard.reason = "tool progress notifications overrun";
                    return Err("MCP tool progress notifications overrun; call cancelled".into());
                }
                Err(broadcast::error::RecvError::Closed) => {
                    guard.reason = "tool progress channel closed";
                    return Err("MCP tool progress channel closed; call cancelled".into());
                }
            }
        }
    };
    guard.peer = None;
    match res {
        Ok(ServerResult::CallToolResult(r)) => serde_json::to_value(r).map_err(|e| e.to_string()),
        Ok(_) => Err("unexpected response to tools/call".into()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The backpressure regression runs alone under nextest. Track live bytes rather than RSS so
    // repeated canceled submissions reveal retained SDK allocations without depending on the OS.
    struct CountingAllocator;
    static LIVE_BYTES: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;
    unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            let ptr = unsafe { std::alloc::System.alloc(layout) };
            if !ptr.is_null() {
                LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
            }
            ptr
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            LIVE_BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
            unsafe { std::alloc::System.dealloc(ptr, layout) };
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
            let next = unsafe { std::alloc::System.realloc(ptr, layout, size) };
            if !next.is_null() {
                LIVE_BYTES.fetch_add(size as isize - layout.size() as isize, Ordering::Relaxed);
            }
            next
        }
    }

    fn progress_test_client() -> (
        Arc<Inner>,
        Service,
        tokio::io::DuplexStream,
        tokio::io::BufReader<tokio::io::DuplexStream>,
        mpsc::UnboundedReceiver<ProgressToken>,
    ) {
        use rmcp::service::serve_directly_with_ct;
        let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
        let inner = Inner::new(spec, None);
        let (remote_write, client_read) = tokio::io::duplex(65536);
        let (client_write, remote_read) = tokio::io::duplex(65536);
        let (seen_tx, seen_rx) = mpsc::unbounded_channel();
        let mut handler = inner.handler();
        handler.progress_seen = Some(seen_tx);
        let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(
            handler,
            (client_read, client_write),
            None,
            CancellationToken::new(),
        );
        (inner, service, remote_write, tokio::io::BufReader::new(remote_read), seen_rx)
    }

    async fn start_progress_test_call(
        inner: &Arc<Inner>,
        service: &Service,
        reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    ) -> (tokio::task::JoinHandle<Result<serde_json::Value, String>>, serde_json::Value) {
        use tokio::io::AsyncBufReadExt;
        let peer = service.peer().clone();
        let sender = inner.clone();
        let task = tokio::spawn(async move {
            call_tool(peer, "echo".into(), serde_json::Map::new(), Duration::from_millis(100), &sender, Some(0)).await
        });
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let request = serde_json::from_str(&line).unwrap();
        (task, request)
    }

    async fn send_test_progress(
        writer: &mut tokio::io::DuplexStream,
        seen: &mut mpsc::UnboundedReceiver<ProgressToken>,
        token: serde_json::Value,
    ) {
        use tokio::io::AsyncWriteExt;
        let event = serde_json::json!({ "jsonrpc":"2.0", "method":"notifications/progress", "params":{"progressToken":token,"progress":1} });
        writer.write_all(format!("{event}\n").as_bytes()).await.unwrap();
        seen.recv().await.unwrap();
        tokio::task::yield_now().await;
    }

    #[tokio::test(start_paused = true)]
    async fn matching_progress_resets_only_its_call_idle_timeout() {
        use tokio::io::AsyncWriteExt;
        let (inner, service, mut writer, mut reader, mut seen) = progress_test_client();
        let (task, request) = start_progress_test_call(&inner, &service, &mut reader).await;
        tokio::time::advance(Duration::from_millis(60)).await;
        send_test_progress(&mut writer, &mut seen, request["params"]["_meta"]["progressToken"].clone()).await;
        tokio::time::advance(Duration::from_millis(60)).await;
        assert!(!task.is_finished(), "matching progress did not extend the idle deadline");
        let response = serde_json::json!({"jsonrpc":"2.0", "id":request["id"], "result":{"content":[{"type":"text","text":"ok"}]}});
        writer.write_all(format!("{response}\n").as_bytes()).await.unwrap();
        assert!(task.await.unwrap().is_ok());
        assert_eq!(inner.progress.receiver_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn human_callback_pauses_idle_and_total_then_restores_remaining_budget() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (inner, service, mut writer, mut reader, _seen) = progress_test_client();
        let (task, _request) = start_progress_test_call(&inner, &service, &mut reader).await;
        tokio::time::advance(Duration::from_millis(40)).await;
        let request = serde_json::json!({"jsonrpc":"2.0", "id":900, "method":"elicitation/create",
            "params":{"mode":"form", "message":"name", "requestedSchema":{"type":"object","properties":{}}}});
        writer.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        let id = match inner.rx.lock().await.recv().await.unwrap() {
            Event::Elicit { id, .. } => id,
            other => panic!("unexpected event: {other:?}"),
        };
        // Longer than both the 100ms idle and 1000ms total budgets.
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(!task.is_finished());
        inner.pending.lock().unwrap().remove(&id).unwrap().send(serde_json::json!({"action":"cancel"})).unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["result"]["action"], "cancel");
        tokio::time::advance(Duration::from_millis(59)).await;
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "remaining idle budget was lost");
        tokio::time::advance(Duration::from_millis(2)).await;
        assert!(task.await.unwrap().unwrap_err().contains("timed out after 100ms"));
        assert_eq!(inner.progress.receiver_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_elicitation_context_clears_pending_and_resumes_active_time() {
        use tokio::io::AsyncWriteExt;
        let (inner, service, mut writer, mut reader, _seen) = progress_test_client();
        let (task, _request) = start_progress_test_call(&inner, &service, &mut reader).await;
        let request = serde_json::json!({"jsonrpc":"2.0", "id":900, "method":"elicitation/create",
            "params":{"mode":"form", "message":"name", "requestedSchema":{"type":"object","properties":{}}}});
        writer.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        let (id, cancel) = match inner.rx.lock().await.recv().await.unwrap() {
            Event::Elicit { id, cancel, .. } => (id, cancel),
            other => panic!("unexpected event: {other:?}"),
        };
        assert!(inner.pending.lock().unwrap().contains_key(&id));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(!task.is_finished());
        let notification =
            serde_json::json!({"jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":900}});
        writer.write_all(format!("{notification}\n").as_bytes()).await.unwrap();
        // rmcp suppresses a response for a cancelled incoming request. Its token still
        // closes the callback and releases the clock rather than waiting for an answer.
        let resumed_at = tokio::time::Instant::now();
        cancel.cancelled().await;
        tokio::time::advance(Duration::from_millis(101)).await;
        assert!(task.await.unwrap().unwrap_err().contains("timed out after 100ms"));
        assert!(resumed_at.elapsed() < Duration::from_secs(1), "cancelled request retained the paused clock");
        assert!(inner.pending.lock().unwrap().is_empty(), "cancelled context retained its answer sender");
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_progress_does_not_extend_idle_timeout() {
        use tokio::io::AsyncBufReadExt;
        let (inner, service, mut writer, mut reader, mut seen) = progress_test_client();
        let (task, _request) = start_progress_test_call(&inner, &service, &mut reader).await;
        tokio::time::advance(Duration::from_millis(60)).await;
        send_test_progress(&mut writer, &mut seen, serde_json::json!("unrelated")).await;
        tokio::time::advance(Duration::from_millis(41)).await;
        assert!(task.await.unwrap().unwrap_err().contains("timed out"));
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let cancel: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(cancel["method"], "notifications/cancelled");
        assert_eq!(inner.progress.receiver_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn continuous_progress_cannot_extend_total_timeout() {
        let (inner, service, mut writer, mut reader, mut seen) = progress_test_client();
        let (task, request) = start_progress_test_call(&inner, &service, &mut reader).await;
        let token = request["params"]["_meta"]["progressToken"].clone();
        for _ in 0..11 {
            tokio::time::advance(Duration::from_millis(90)).await;
            send_test_progress(&mut writer, &mut seen, token.clone()).await;
        }
        tokio::time::advance(Duration::from_millis(11)).await;
        assert!(task.await.unwrap().unwrap_err().contains("total timeout"));
        assert_eq!(inner.progress.receiver_count(), 0);
    }

    #[tokio::test]
    async fn canceled_tool_call_releases_progress_receiver_and_notifies_server() {
        use tokio::io::AsyncBufReadExt;
        let (inner, service, _writer, mut reader, _seen) = progress_test_client();
        let (task, _request) = start_progress_test_call(&inner, &service, &mut reader).await;
        assert_eq!(inner.progress.receiver_count(), 1);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let cancel: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(cancel["method"], "notifications/cancelled");
        assert_eq!(inner.progress.receiver_count(), 0);
    }

    #[tokio::test]
    async fn progress_overrun_fails_and_releases_receiver() {
        use tokio::io::AsyncBufReadExt;
        let (inner, service, _writer, mut reader, _seen) = progress_test_client();
        let peer = service.peer().clone();
        let sender = inner.clone();
        let (checked_tx, checked_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            call_tool_with_before_submit(
                peer,
                "echo".into(),
                serde_json::Map::new(),
                Duration::from_secs(3),
                &sender,
                Some(0),
                async move {
                    let _ = checked_tx.send(());
                    let _ = release_rx.await;
                },
            )
            .await
        });
        checked_rx.await.unwrap();
        for n in 0..=PROGRESS_CAPACITY {
            let _ = inner.progress.send(ProgressToken(rmcp::model::NumberOrString::Number(n as i64)));
        }
        release_tx.send(()).unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(task.await.unwrap().unwrap_err().contains("overrun"));
        line.clear();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let cancel: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(cancel["method"], "notifications/cancelled");
        assert_eq!(inner.progress.receiver_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canceled_backpressured_submissions_do_not_accumulate_progress_watchers() {
        // Isolate allocation accounting even when `cargo test` runs other tests concurrently.
        const CHILD: &str = "MARE_TEST_MCP_BACKPRESSURE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "mcp::conn::tests::canceled_backpressured_submissions_do_not_accumulate_progress_watchers",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use rmcp::service::{RxJsonRpcMessage, TxJsonRpcMessage, serve_directly_with_ct};
        use rmcp::transport::Transport;
        use std::sync::{Condvar, Mutex as ThreadMutex};
        struct FrozenTransport {
            entered: Option<oneshot::Sender<()>>,
            latch: Arc<(ThreadMutex<bool>, Condvar)>,
        }
        impl Transport<RoleClient> for FrozenTransport {
            type Error = std::io::Error;
            fn send(
                &mut self,
                _: TxJsonRpcMessage<RoleClient>,
            ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
                std::future::ready(Ok(()))
            }
            async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
                if let Some(entered) = self.entered.take() {
                    let _ = entered.send(());
                }
                let (lock, cond) = &*self.latch;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cond.wait(released).unwrap();
                }
                None
            }
            async fn close(&mut self) -> Result<(), Self::Error> {
                Ok(())
            }
        }
        struct Release(Arc<(ThreadMutex<bool>, Condvar)>);
        impl Drop for Release {
            fn drop(&mut self) {
                let (lock, cond) = &*self.0;
                *lock.lock().unwrap() = true;
                cond.notify_all();
            }
        }
        let latch = Arc::new((ThreadMutex::new(false), Condvar::new()));
        let _release = Release(latch.clone());
        let (entered_tx, entered_rx) = oneshot::channel();
        let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
        let inner = Inner::new(spec, None);
        let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(
            inner.handler(),
            FrozenTransport { entered: Some(entered_tx), latch },
            None,
            CancellationToken::new(),
        );
        entered_rx.await.unwrap();
        let peer = service.peer().clone();
        // rmcp's Peer channel holds 1024 messages; its service loop is paused in receive.
        for _ in 0..1024 {
            let params = CallToolRequestParams::new("filler").with_arguments(serde_json::Map::new());
            peer.send_request_with_option(
                ClientRequest::CallToolRequest(CallToolRequest::new(params)),
                PeerRequestOptions::no_options(),
            )
            .await
            .unwrap();
        }
        let before = LIVE_BYTES.load(Ordering::SeqCst);
        for _ in 0..4000 {
            let pending = tokio::task::unconstrained(call_tool(
                peer.clone(),
                "echo".into(),
                serde_json::Map::new(),
                Duration::from_secs(30),
                &inner,
                Some(0),
            ));
            tokio::pin!(pending);
            assert!(
                futures_util::poll!(pending.as_mut()).is_pending(),
                "submission did not experience queue backpressure"
            );
        }
        assert_eq!(inner.progress.receiver_count(), 0, "canceled submissions retained subscribers");
        let result = call_tool(
            peer.clone(),
            "timeout".into(),
            serde_json::Map::new(),
            Duration::from_millis(1),
            &inner,
            Some(0),
        )
        .await;
        assert!(result.unwrap_err().contains("could not be submitted"));
        assert!(inner.dispatch_gate.try_lock().is_ok(), "submission timeout retained the gate");
        assert_eq!(inner.progress.receiver_count(), 0, "timed-out submission retained its subscriber");
        let after = LIVE_BYTES.load(Ordering::SeqCst);
        let growth = after - before;
        eprintln!("retained bytes after canceled submissions: {growth}");
        assert!(growth < 64 * 1024, "canceled submissions retained {growth} bytes");
    }

    #[tokio::test]
    async fn notification_between_final_check_and_send_never_enqueues_stale_call() {
        use rmcp::service::serve_directly_with_ct;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
        let inner = Inner::new(spec, None);
        let (mut remote_write, client_read) = tokio::io::duplex(4096);
        let (client_write, remote_read) = tokio::io::duplex(4096);
        let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(
            inner.handler(),
            (client_read, client_write),
            None,
            CancellationToken::new(),
        );
        let peer = service.peer().clone();
        let expected = inner.tools_generation();
        // The outer MCP binding has checked `expected` and is paused immediately before
        // submitting the real rmcp request. A notification wins during that pause.
        remote_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while inner.tools_generation() == expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let sender = inner.clone();
        let task = tokio::spawn(async move {
            call_tool(peer, "echo".into(), serde_json::Map::new(), Duration::from_secs(3), &sender, Some(expected))
                .await
        });
        let mut line = String::new();
        let read =
            tokio::time::timeout(Duration::from_millis(200), BufReader::new(remote_read).read_line(&mut line)).await;
        assert!(read.is_err(), "stale call was enqueued after notification: {line}");
        assert!(task.await.unwrap().unwrap_err().contains("definition changed"));
    }

    #[tokio::test]
    async fn notification_overlapping_a_paused_submission_is_ordered_after_enqueue() {
        use rmcp::service::serve_directly_with_ct;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
        let inner = Inner::new(spec, None);
        let (mut remote_write, client_read) = tokio::io::duplex(4096);
        let (client_write, remote_read) = tokio::io::duplex(4096);
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
        let mut handler = inner.handler();
        handler.notification_seen = Some(seen_tx);
        let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(
            handler,
            (client_read, client_write),
            None,
            CancellationToken::new(),
        );
        let peer = service.peer().clone();
        let sender = inner.clone();
        let (checked_tx, checked_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            call_tool_with_before_submit(
                peer,
                "echo".into(),
                serde_json::Map::new(),
                Duration::from_secs(3),
                &sender,
                Some(0),
                async move {
                    let _ = checked_tx.send(());
                    let _ = release_rx.await;
                },
            )
            .await
        });
        checked_rx.await.unwrap();
        remote_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), seen_rx.recv()).await.unwrap().unwrap();
        assert_eq!(inner.tools_generation(), 0, "notification must wait for the checked submission");
        release_tx.send(()).unwrap();
        let mut reader = BufReader::new(remote_read);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["method"], "tools/call");
        tokio::time::timeout(Duration::from_secs(2), async {
            while inner.tools_generation() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("notification did not proceed after enqueue");
        assert!(!task.is_finished(), "the remote tool has not replied yet");
        let response = serde_json::json!({"jsonrpc":"2.0", "id":request["id"], "result":{"content":[{"type":"text","text":"ok"}]}});
        remote_write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
        assert!(task.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn tool_submission_releases_gate_before_waiting_for_remote_response() {
        use rmcp::service::serve_directly_with_ct;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
        let inner = Inner::new(spec, None);
        let (mut remote_write, client_read) = tokio::io::duplex(4096);
        let (client_write, remote_read) = tokio::io::duplex(4096);
        let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(
            inner.handler(),
            (client_read, client_write),
            None,
            CancellationToken::new(),
        );
        let peer = service.peer().clone();
        let sender = inner.clone();
        let task = tokio::spawn(async move {
            call_tool(peer, "echo".into(), serde_json::Map::new(), Duration::from_secs(3), &sender, Some(0)).await
        });
        let mut line = String::new();
        let mut reader = BufReader::new(remote_read);
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["method"], "tools/call");
        remote_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while inner.tools_generation() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("notification blocked while waiting for the tool response");
        assert!(!task.is_finished(), "the remote tool has not replied yet");
        let response = serde_json::json!({"jsonrpc":"2.0", "id":request["id"], "result":{"content":[{"type":"text","text":"ok"}]}});
        remote_write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
        assert!(task.await.unwrap().is_ok());
    }

    #[test]
    fn mcp_env_values_convert_scalars_and_reject_tables() {
        assert_eq!(env_value("A", &serde_json::json!("x")).unwrap(), "x");
        assert_eq!(env_value("A", &serde_json::json!(3)).unwrap(), "3");
        assert_eq!(env_value("A", &serde_json::json!(true)).unwrap(), "true");
        assert!(env_value("A", &serde_json::json!({ "x": 1 })).unwrap_err().contains("env.A"));
    }

    #[test]
    fn mcp_sse_type_is_a_clear_error_and_timeouts_are_capped() {
        let e = Spec::parse(serde_json::json!({ "url": "http://x/sse", "type": "sse" })).err().unwrap();
        assert!(e.contains("SSE") && e.contains("/mcp"), "{e}");
        let s = Spec::parse(serde_json::json!({ "command": "x", "timeout_ms": 10_000_000 })).ok().unwrap();
        assert_eq!(s.startup, MAX_STARTUP);
        let s = Spec::parse(serde_json::json!({ "command": "x" })).ok().unwrap();
        assert_eq!(s.startup, DEFAULT_STARTUP);
    }

    #[test]
    fn mcp_retryable_http_errors() {
        for e in
            ["HTTP 503", "Transport send error: HTTP 429 Too Many", "HTTP 408: slow", "error sending request for url"]
        {
            assert!(is_retryable_http(e), "{e}");
        }
        for e in ["HTTP 401", "HTTP 404", "JSON-RPC error: bad"] {
            assert!(!is_retryable_http(e), "{e}");
        }
    }
}
