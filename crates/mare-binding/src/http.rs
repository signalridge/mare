//! `mare.http`: requests with streaming bodies and SSE iteration; a one-shot local
//! callback listener for OAuth logins.

use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use mlua::{Lua, LuaSerdeExt, Table, UserData, UserDataMethods, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::task::opt_token;
use crate::sse::{self, Caps as SseCaps};
use mare_shared::lua::{json_to_lua, lua_to_json, rt_err};

type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;
struct GuardedStream {
    inner: ByteStream,
    _guard: Option<ShimGuard>,
}

impl Stream for GuardedStream {
    type Item = reqwest::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// The decoder plus the SSE last event ID buffer.
struct SseStream {
    blocks: sse::Blocks<ByteStream>,
    last_id: String,
}

pub struct Response {
    status: u16,
    url: String,
    headers: Vec<(String, String)>,
    body: AsyncMutex<Option<ByteStream>>,
    sse: AsyncMutex<Option<SseStream>>,
    close_token: CancellationToken,
    /// set by the UTF-8 guard when the SSE body can't be valid UTF-8
    bad_utf8: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// caps on one SSE line and on one event's accumulated bytes (SPEC §8.1 part one)
    caps: SseCaps,
    /// idle watchdog (SPEC §8.1 part one, dsh `adapter.ts:68-77`): no bytes at all for this long
    /// fails the read. Measured on raw bytes, so SSE heartbeat comments count as activity.
    idle: Option<Duration>,
    deadline: Option<tokio::time::Instant>,
    last_activity: std::sync::Arc<std::sync::Mutex<std::time::Instant>>,
}

/// Error prefixes the `llm` classifier keys on (SPEC §8.1 part one): `transport:` = any failure
/// sending or reading (retryable, fresh connection); `malformed_response:` = a stream that can't
/// be parsed (typed protocols don't retry); `aborted` = the caller cancelled (never wrapped).
const TRANSPORT: &str = "transport: ";
const MALFORMED: &str = "malformed_response: ";

/// SSE input must be UTF-8. The SSE decoder (crate::sse) only validates a line once it is
/// complete, so bytes that can never become valid (a sequence the decoder rejects, or a pending
/// remainder longer than any UTF-8 sequence) are caught here as they arrive, comments included:
/// stop the stream and flag a `malformed_response` instead.
fn utf8_guarded(s: ByteStream, bad: std::sync::Arc<std::sync::atomic::AtomicBool>) -> ByteStream {
    let mut pending: Vec<u8> = Vec::new();
    Box::pin(s.scan((), move |_, item| {
        let out = match item {
            Ok(b) => {
                pending.extend_from_slice(&b);
                match std::str::from_utf8(&pending) {
                    Ok(_) => {
                        pending.clear();
                        Some(Ok(b))
                    }
                    Err(e) if e.error_len().is_some() || pending.len() - e.valid_up_to() > 4 => {
                        bad.store(true, std::sync::atomic::Ordering::SeqCst);
                        None
                    }
                    Err(e) => {
                        pending.drain(..e.valid_up_to());
                        Some(Ok(b))
                    }
                }
            }
            Err(e) => Some(Err(e)),
        };
        std::future::ready(out)
    }))
}

/// The SSE decoding pipeline over a raw body: the UTF-8 guard, then mare's decoder. Comment
/// lines (heartbeats) stamp the idle watchdog too, although their bytes already did.
fn sse_pipeline(
    body: ByteStream,
    caps: SseCaps,
    bad: std::sync::Arc<std::sync::atomic::AtomicBool>,
    last: std::sync::Arc<std::sync::Mutex<std::time::Instant>>,
) -> SseStream {
    let on_comment = Box::new(move |_: &[u8]| {
        if let Ok(mut l) = last.lock() {
            *l = std::time::Instant::now();
        }
    });
    SseStream { blocks: sse::Blocks::new(utf8_guarded(body, bad), caps, on_comment), last_id: String::new() }
}

/// Wrap a body stream so every chunk (heartbeat comments included) stamps `last`.
fn stamped(s: ByteStream, last: std::sync::Arc<std::sync::Mutex<std::time::Instant>>) -> ByteStream {
    Box::pin(s.inspect(move |_| {
        if let Ok(mut l) = last.lock() {
            *l = std::time::Instant::now();
        }
    }))
}

/// `next()` on a stream under the cancel/close token, overall request deadline, and idle watchdog:
/// wakes on cancel/`close()`, when the deadline passes, or when the idle period since the last
/// *byte* (not the last parsed event) has passed.
async fn next_watched<S: Stream + Unpin>(this: &Response, s: &mut S) -> mlua::Result<Option<S::Item>> {
    if this.close_token.is_cancelled() {
        return Err(rt_err("aborted"));
    }
    if this.idle.is_none() && this.deadline.is_none() {
        return tokio::select! {
            biased;
            _ = this.close_token.cancelled() => Err(rt_err("aborted")),
            v = s.next() => Ok(v),
        };
    }
    let mut next = s.next();
    loop {
        let idle_wait = match this.idle {
            Some(idle) => {
                let since = this.last_activity.lock().map(|l| l.elapsed()).unwrap_or_default();
                if since >= idle {
                    return Err(rt_err(format!("{TRANSPORT}stream idle for {}s", idle.as_secs())));
                }
                Some(idle - since)
            }
            None => None,
        };
        let deadline_wait = match this.deadline {
            Some(dl) => match dl.checked_duration_since(tokio::time::Instant::now()) {
                Some(rem) if !rem.is_zero() => Some(rem),
                _ => return Err(rt_err(format!("{TRANSPORT}request timed out"))),
            },
            None => None,
        };
        let wait_dur = match (idle_wait, deadline_wait) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => unreachable!("checked above"),
        };
        let wait = tokio::time::sleep(wait_dur);
        tokio::select! {
            biased;
            _ = this.close_token.cancelled() => return Err(rt_err("aborted")),
            v = &mut next => return Ok(v),
            _ = wait => {}
        }
    }
}

async fn cancellable<T>(tok: &Option<CancellationToken>, f: impl std::future::Future<Output = T>) -> mlua::Result<T> {
    match tok {
        Some(t) => tokio::select! {
            v = f => Ok(v),
            _ = t.cancelled() => Err(rt_err("aborted")),
        },
        None => Ok(f.await),
    }
}

/// The whole remaining body, under the cancel token and the idle watchdog.
async fn read_all(this: &Response) -> mlua::Result<Vec<u8>> {
    let mut g = this.body.lock().await;
    let mut out = Vec::new();
    if let Some(mut s) = g.take() {
        while let Some(c) = next_watched(this, &mut s).await? {
            let b = c.map_err(|e| {
                if e.is_timeout() {
                    rt_err(format!("{TRANSPORT}request timed out: {e}"))
                } else {
                    rt_err(format!("{TRANSPORT}{e}"))
                }
            })?;
            out.extend_from_slice(&b);
        }
    }
    Ok(out)
}

fn headers_table(lua: &Lua, h: &[(String, String)]) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    for (k, v) in h {
        t.set(k.as_str(), v.as_str())?;
    }
    Ok(t)
}

impl UserData for Response {
    fn add_fields<F: mlua::UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("status", |_, this| Ok(this.status));
        f.add_field_method_get("url", |_, this| Ok(this.url.clone()));
        f.add_field_method_get("ok", |_, this| Ok((200..300).contains(&this.status)));
        f.add_field_method_get("headers", |lua, this| headers_table(lua, &this.headers));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // read() -> next body chunk | nil
        m.add_async_method("read", |lua, this, ()| async move {
            let mut g = this.body.lock().await;
            let Some(s) = g.as_mut() else { return Ok(Value::Nil) };
            match next_watched(&this, s).await {
                Ok(Some(Ok(b))) => Ok(Value::String(lua.create_string(&b)?)),
                Ok(Some(Err(e))) => {
                    g.take();
                    if e.is_timeout() {
                        Err(rt_err(format!("{TRANSPORT}request timed out: {e}")))
                    } else {
                        Err(rt_err(format!("{TRANSPORT}{e}")))
                    }
                }
                Ok(None) => {
                    g.take();
                    Ok(Value::Nil)
                }
                Err(e) => {
                    g.take();
                    Err(e)
                }
            }
        });
        // text() -> whole remaining body. Same idle watchdog and `transport:` prefix as read(), so
        // a reset or a stalled error body (llm.http_error reads it) is retryable, not a hang.
        m.add_async_method("text", |lua, this, ()| async move {
            let out = read_all(&this).await?;
            lua.create_string(&out)
        });
        m.add_async_method("json", |lua, this, ()| async move {
            let out = read_all(&this).await?;
            let v: serde_json::Value =
                serde_json::from_slice(&out).map_err(|e| rt_err(format!("{MALFORMED}invalid JSON body: {e}")))?;
            json_to_lua(&lua, &v)
        });
        // next_event() -> {event, data, id} | nil  (SSE)
        m.add_async_method("next_event", |lua, this, ()| async move {
            let mut sg = this.sse.lock().await;
            if sg.is_none() {
                let body = this.body.lock().await.take();
                if let Some(b) = body {
                    *sg = Some(sse_pipeline(b, this.caps, this.bad_utf8.clone(), this.last_activity.clone()));
                } else {
                    return Ok(Value::Nil);
                }
            }
            let s = sg.as_mut().unwrap();
            loop {
                let next = match next_watched(&this, &mut s.blocks).await {
                    Ok(v) => v,
                    Err(e) => {
                        sg.take();
                        return Err(e);
                    }
                };
                if this.bad_utf8.load(std::sync::atomic::Ordering::SeqCst) {
                    sg.take();
                    return Err(rt_err(format!("{MALFORMED}stream is not valid UTF-8")));
                }
                let block = match next {
                    Some(Ok(block)) => block,
                    Some(Err(sse::Error::Body(e))) => {
                        sg.take();
                        return Err(rt_err(format!("{TRANSPORT}stream error: {e}")));
                    }
                    // over a cap, or a field that isn't UTF-8: not retried
                    Some(Err(e)) => {
                        sg.take();
                        return Err(rt_err(format!("{MALFORMED}{e}")));
                    }
                    None => {
                        sg.take();
                        return Ok(Value::Nil);
                    }
                };
                // a block without data (only id / retry / event) dispatches nothing
                let Some(ev) = sse::dispatch(&mut s.last_id, block) else { continue };
                let t = lua.create_table()?;
                t.set("event", ev.event)?;
                t.set("data", ev.data)?;
                if !ev.id.is_empty() {
                    t.set("id", ev.id)?;
                }
                return Ok(Value::Table(t));
            }
        });
        m.add_async_method("close", |_, this, ()| async move {
            this.close_token.cancel();
            this.body.lock().await.take();
            this.sse.lock().await.take();
            Ok(())
        });
    }
}

#[cfg(any(debug_assertions, test))]
static TEST_OFFLINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(cfg!(test));

/// Enable the test-only offline guard (blocks non-loopback HTTP/WS targets in test builds).
pub fn enable_test_offline() {
    #[cfg(any(debug_assertions, test))]
    TEST_OFFLINE.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(any(debug_assertions, test))]
pub(crate) fn offline_guard_active() -> bool {
    if std::env::var("MARE_TEST_ALLOW_LIVE").as_deref() == Ok("1") {
        return false;
    }
    TEST_OFFLINE.load(std::sync::atomic::Ordering::Relaxed) || std::env::var("MARE_TEST_OFFLINE").as_deref() == Ok("1")
}

#[cfg(not(any(debug_assertions, test)))]
pub(crate) fn offline_guard_active() -> bool {
    false
}

/// Whether `host` is a loopback name (`localhost`, `*.localhost`) or loopback IP (`127.0.0.0/8`, `::1`).
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    match h.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
        Err(_) => false,
    }
}

fn is_loopback_url(url: &url::Url) -> bool {
    url.host_str().is_none_or(is_loopback_host)
}

/// Refuse non-loopback URLs when the offline test guard is active.
pub(crate) fn check_offline_url(raw: &str) -> Result<(), String> {
    if !offline_guard_active() {
        return Ok(());
    }
    if let Ok(u) = url::Url::parse(raw)
        && let Some(host) = u.host_str()
        && !is_loopback_host(host)
    {
        return Err(format!("offline test guard: {host} is not a loopback address; tests stay off the network"));
    }
    Ok(())
}

/// Refuse non-loopback proxy URLs (including bare `host:port` forms) when the offline test guard is active.
pub(crate) fn check_offline_proxy(raw: &str) -> Result<(), String> {
    if !offline_guard_active() {
        return Ok(());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let normalized = if trimmed.contains("://") { trimmed.to_string() } else { format!("http://{trimmed}") };
    check_offline_url(&normalized)
}

fn cidr_matches(ip: std::net::IpAddr, pattern: &str) -> bool {
    let Some((net_str, prefix_str)) = pattern.split_once('/') else { return false };
    let (Ok(net), Ok(prefix)) = (net_str.parse::<std::net::IpAddr>(), prefix_str.parse::<u32>()) else {
        return false;
    };
    match (ip, net) {
        (std::net::IpAddr::V4(a), std::net::IpAddr::V4(b)) if prefix <= 32 => {
            let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (std::net::IpAddr::V6(a), std::net::IpAddr::V6(b)) if prefix <= 128 => {
            let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        _ => false,
    }
}

fn no_proxy_matches(url: &url::Url, env: &dyn Fn(&str) -> Option<String>) -> bool {
    let Some(raw) = env("NO_PROXY").or_else(|| env("no_proxy")) else { return false };
    let Some(host) = url.host_str() else { return false };
    let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    let host_ip = host.parse::<std::net::IpAddr>().ok();
    let port = url.port_or_known_default();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if entry == "*" {
            return true;
        }
        let (pat_host, pat_port) = if let Some(rest) = entry.strip_prefix('[') {
            let Some((h, after)) = rest.split_once(']') else { continue };
            let p = after.strip_prefix(':').and_then(|s| s.parse::<u16>().ok());
            if !after.is_empty() && p.is_none() {
                continue;
            }
            (h, p)
        } else if entry.matches(':').count() == 1 {
            let Some((h, p_str)) = entry.split_once(':') else { continue };
            let Ok(p) = p_str.parse::<u16>() else { continue };
            (h, Some(p))
        } else {
            (entry, None)
        };
        if let Some(pp) = pat_port
            && Some(pp) != port
        {
            continue;
        }
        let pat = pat_host.to_ascii_lowercase();
        if let Some(ip) = host_ip
            && cidr_matches(ip, &pat)
        {
            return true;
        }
        if let Some(suffix) = pat.strip_prefix('.') {
            if host == suffix || host.ends_with(&pat) {
                return true;
            }
        } else if host == pat || host.ends_with(&format!(".{pat}")) {
            return true;
        }
    }
    false
}

pub(crate) fn check_offline_proxy_for_url_with(
    raw_url: &str,
    explicit_proxy: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(), String> {
    if !offline_guard_active() {
        return Ok(());
    }
    let parsed = url::Url::parse(raw_url).ok();
    if parsed.as_ref().is_some_and(|u| no_proxy_matches(u, env)) {
        return Ok(());
    }
    if let Some(proxy) = explicit_proxy {
        check_offline_proxy(proxy)?;
    }
    let vars: &[&str] = match parsed.as_ref().map(|u| u.scheme()) {
        Some("http") => &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"],
        Some("https") => &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"],
        _ => crate::proxyenv::PROXY_VARS,
    };
    for k in vars {
        if let Some(v) = env(k) {
            check_offline_proxy(&v)?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn check_offline_proxy_env_with(env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    if !offline_guard_active() {
        return Ok(());
    }
    for k in crate::proxyenv::PROXY_VARS {
        if let Some(v) = env(k) {
            check_offline_proxy(&v)?;
        }
    }
    Ok(())
}

struct OfflineDnsResolver;

impl reqwest::dns::Resolve for OfflineDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let offline = offline_guard_active();
            if offline && !is_loopback_host(&host) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("offline test guard: {host} is not a loopback address; tests stay off the network"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .filter(|sa| !offline || sa.ip().is_loopback())
                .collect();
            if offline && addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("offline test guard: {host} resolved to no loopback address; tests stay off the network"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Every `mare.http` client starts here: user agent, connect timeout, the proxy variables
/// reqwest reads itself (`HTTP(S)_PROXY`, `ALL_PROXY`, `NO_PROXY` via reqwest's NoProxy, as Codex
/// `outbound_proxy.rs:409-429` does) and a custom CA bundle.
pub(crate) fn base_builder_with(env: &dyn Fn(&str) -> Option<String>) -> Result<reqwest::ClientBuilder, String> {
    crate::proxyenv::check_supported(env)?;
    let mut b = reqwest::Client::builder()
        .user_agent(concat!("mare/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .dns_resolver(std::sync::Arc::new(OfflineDnsResolver))
        .redirect(redirect_policy(Redirect::Follow, MAX_REDIRECTS));
    for cert in custom_ca()? {
        b = b.add_root_certificate(cert);
    }
    Ok(b)
}

pub(crate) fn base_builder() -> Result<reqwest::ClientBuilder, String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    base_builder_with(&env)
}

/// The custom CA certificates (`crate::cacerts`: `MARE_CA_CERTIFICATE`, else `SSL_CERT_FILE` +
/// `SSL_CERT_DIR`) as reqwest roots.
fn custom_ca() -> Result<Vec<reqwest::Certificate>, String> {
    crate::cacerts::load_from_env()?
        .iter()
        .map(|der| reqwest::Certificate::from_der(der.as_ref()).map_err(|e| format!("custom CA certificate: {e}")))
        .collect()
}

/// Build a client with an error a user can act on: reqwest only says "builder error"; the cause
/// (e.g. a Linux image without any CA certificates, found by the Harbor evals) is in the chain.
pub(crate) fn build_client(b: reqwest::ClientBuilder) -> Result<reqwest::Client, String> {
    b.build().map_err(|e| {
        let mut msg = String::from("could not set up the HTTP client");
        let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&e);
        while let Some(c) = src {
            msg.push_str(": ");
            msg.push_str(&c.to_string());
            src = c.source();
        }
        if !crate::cacerts::custom_ca_configured() {
            msg.push_str(crate::cacerts::no_roots_hint());
        }
        msg
    })
}

fn client() -> mlua::Result<&'static reqwest::Client> {
    static C: std::sync::OnceLock<Result<reqwest::Client, String>> = std::sync::OnceLock::new();
    C.get_or_init(|| base_builder().and_then(build_client)).as_ref().map_err(|e| rt_err(e.clone()))
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestClient(reqwest::Client);

#[cfg(test)]
pub(crate) struct TestRequestBuilder {
    inner: reqwest::RequestBuilder,
    offline_err: Option<String>,
}

#[cfg(test)]
impl TestClient {
    pub(crate) fn request(&self, method: reqwest::Method, url: impl AsRef<str>) -> TestRequestBuilder {
        let raw = url.as_ref();
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let offline_err = check_offline_url(raw).and_then(|()| check_offline_proxy_for_url_with(raw, None, &env)).err();
        TestRequestBuilder { inner: self.0.request(method, raw), offline_err }
    }

    pub(crate) fn get(&self, url: impl AsRef<str>) -> TestRequestBuilder {
        self.request(reqwest::Method::GET, url)
    }

    pub(crate) fn post(&self, url: impl AsRef<str>) -> TestRequestBuilder {
        self.request(reqwest::Method::POST, url)
    }
}

#[cfg(test)]
impl TestRequestBuilder {
    pub(crate) fn header<K, V>(mut self, key: K, value: V) -> Self
    where
        reqwest::header::HeaderName: TryFrom<K>,
        <reqwest::header::HeaderName as TryFrom<K>>::Error: Into<::http::Error>,
        reqwest::header::HeaderValue: TryFrom<V>,
        <reqwest::header::HeaderValue as TryFrom<V>>::Error: Into<::http::Error>,
    {
        self.inner = self.inner.header(key, value);
        self
    }

    pub(crate) fn body<T: Into<reqwest::Body>>(mut self, body: T) -> Self {
        self.inner = self.inner.body(body);
        self
    }

    pub(crate) async fn send(self) -> Result<reqwest::Response, String> {
        if let Some(err) = self.offline_err {
            return Err(err);
        }
        self.inner.send().await.map_err(|e| {
            let mut msg = e.to_string();
            let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&e);
            while let Some(c) = src {
                msg.push_str(": ");
                msg.push_str(&c.to_string());
                src = c.source();
            }
            msg
        })
    }
}

#[cfg(test)]
pub(crate) fn test_client() -> TestClient {
    TestClient(build_client(base_builder().unwrap()).unwrap())
}

/// Like [`test_client`] but redirects are returned, not followed (the offline guard still applies).
#[cfg(test)]
pub(crate) fn test_client_no_redirect() -> TestClient {
    TestClient(
        build_client(base_builder().unwrap().redirect(redirect_policy(Redirect::Manual, MAX_REDIRECTS))).unwrap(),
    )
}

#[cfg(test)]
pub(crate) async fn test_get(url: impl AsRef<str>) -> Result<reqwest::Response, String> {
    test_client().get(url).send().await
}

/// A client that never reuses pooled connections: retries after a transport failure must not get
/// the broken (HTTP/2) connection back from the pool (jcode `jcode-provider-core/src/lib.rs:866-882`).
fn fresh_client() -> mlua::Result<reqwest::Client> {
    build_client(base_builder().map_err(rt_err)?.pool_max_idle_per_host(0)).map_err(rt_err)
}

/// `Retry-After` (seconds or an HTTP date) and `retry-after-ms`, in milliseconds (pi
/// `provider-retry.ts:54`). Past dates give 0; unparseable values give None.
pub fn retry_after_ms(headers: &[(String, String)]) -> Option<u64> {
    let get = |n: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.trim());
    if let Some(ms) = get("retry-after-ms").and_then(|v| v.parse::<f64>().ok())
        && ms.is_finite()
        && ms >= 0.0
    {
        return Some(ms as u64);
    }
    let v = get("retry-after")?;
    if let Ok(secs) = v.parse::<f64>() {
        return (secs.is_finite() && secs >= 0.0).then_some((secs * 1000.0) as u64);
    }
    let when = jiff::fmt::rfc2822::parse(v).ok()?;
    let ms = when.timestamp().as_millisecond() - jiff::Timestamp::now().as_millisecond();
    Some(ms.max(0) as u64)
}

/// The parts of a request that every hop re-sends (redirects are followed by hand when the
/// network is restricted, so each hop can be re-authorized).
struct Parts {
    method: reqwest::Method,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    timeout: Option<Duration>,
    /// waiting for the response headers (jcode `transport.rs:13-30`)
    header_timeout: Option<Duration>,
    /// a new connection, not one from the pool
    fresh: bool,
    /// a provider's own proxy and connect timeout (`mare.provider{ proxy, connect_timeout_ms }`,
    /// SPEC §3.3.2); unset = the environment's proxy settings and the default timeout
    route: Route,
    redirect: Redirect,
    max_redirects: usize,
}

/// Explicit redirect controls only narrow the core network authorization policy.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum Redirect {
    #[default]
    Follow,
    Manual,
    SameOrigin,
}

fn redirect_policy(mode: Redirect, max: usize) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if offline_guard_active() && !is_loopback_url(attempt.url()) {
            let msg = format!(
                "offline test guard: redirect to {} is not a loopback address; tests stay off the network",
                attempt.url().host_str().unwrap_or("<unknown>")
            );
            return attempt.error(msg);
        }
        if mode == Redirect::Manual {
            return attempt.stop();
        }
        if attempt.previous().len() > max {
            return attempt.error("too many redirects");
        }
        if mode == Redirect::SameOrigin
            && attempt.previous().first().is_some_and(|u| u.origin() != attempt.url().origin())
        {
            return attempt.error("cross-origin redirect blocked");
        }
        attempt.follow()
    })
}

fn strip_userinfo(u: &mut url::Url) {
    let _ = u.set_username("");
    let _ = u.set_password(None);
}

#[derive(Clone, Default, PartialEq, Eq, Hash)]
struct Route {
    proxy: Option<String>,
    connect_timeout_ms: Option<u64>,
}

fn apply_route(mut b: reqwest::ClientBuilder, r: &Route, fresh: bool) -> mlua::Result<reqwest::ClientBuilder> {
    if let Some(p) = &r.proxy {
        let lower = p.trim().to_ascii_lowercase();
        if lower.starts_with("socks") {
            let safe = mare_shared::redact::redact_str(p);
            return Err(rt_err(format!("proxy {safe}: SOCKS proxies are not supported — use an HTTP or HTTPS proxy")));
        }
        let proxy = reqwest::Proxy::all(p.as_str())
            .map_err(|e| {
                let safe_p = mare_shared::redact::redact_str(p);
                let safe_e = mare_shared::redact::redact_str(&e.to_string());
                rt_err(format!("invalid proxy {safe_p}: {safe_e}"))
            })?
            .no_proxy(reqwest::NoProxy::from_env());
        b = b.proxy(proxy);
    }
    if let Some(ms) = r.connect_timeout_ms {
        b = b.connect_timeout(Duration::from_millis(ms));
    }
    if fresh {
        b = b.pool_max_idle_per_host(0);
    }
    Ok(b)
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ClientKey {
    route: Route,
    redirect: Redirect,
    max_redirects: usize,
}

/// A client for a non-default route or redirect policy: an explicit proxy (with the environment's
/// `NO_PROXY` still applied through reqwest's own `NoProxy`, as for the default client), connect
/// timeout, and redirect policy. Kept per `(route, redirect, max_redirects)` so pooled connections
/// and warmup are reused.
fn route_client(r: &Route, redirect: Redirect, max_redirects: usize, fresh: bool) -> mlua::Result<reqwest::Client> {
    static CACHE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<ClientKey, reqwest::Client>>> =
        std::sync::LazyLock::new(Default::default);
    let key = ClientKey { route: r.clone(), redirect, max_redirects };
    if !fresh && let Some(c) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(c.clone());
    }
    let mut b = base_builder().map_err(rt_err)?;
    if redirect != Redirect::Follow || max_redirects != MAX_REDIRECTS {
        b = b.redirect(redirect_policy(redirect, max_redirects));
    }
    let b = apply_route(b, r, fresh)?;
    let c = build_client(b).map_err(rt_err)?;
    if !fresh {
        CACHE.lock().unwrap_or_else(|e| e.into_inner()).insert(key, c.clone());
    }
    Ok(c)
}

/// Send under the cancel token and the header timeout; failures are `transport:` errors.
async fn send(
    rb: reqwest::RequestBuilder,
    p: &Parts,
    tok: &Option<CancellationToken>,
) -> mlua::Result<reqwest::Response> {
    let fut = rb.send();
    let res = match p.header_timeout {
        Some(t) => match tokio::time::timeout(t, cancellable(tok, fut)).await {
            Ok(r) => r?,
            Err(_) => return Err(rt_err(format!("{TRANSPORT}no response headers within {}s", t.as_secs()))),
        },
        None => cancellable(tok, fut).await?,
    };
    res.map_err(|e| {
        let mut detail = e.to_string();
        let mut src = std::error::Error::source(&e);
        while let Some(c) = src {
            detail.push_str(": ");
            detail.push_str(&c.to_string());
            src = c.source();
        }
        let safe = mare_shared::redact::redact_str(&detail);
        rt_err(if e.is_timeout() {
            format!("{TRANSPORT}request timed out: {safe}")
        } else {
            format!("{TRANSPORT}request failed: {safe}")
        })
    })
}

fn parts(lua: &Lua, opts: &Table) -> mlua::Result<Parts> {
    let method: String = opts.get::<Option<String>>("method")?.unwrap_or_else(|| "GET".into());
    let method = reqwest::Method::from_bytes(method.to_uppercase().as_bytes()).map_err(rt_err)?;
    let mut headers = vec![];
    if let Some(h) = opts.get::<Option<Table>>("headers")? {
        for p in h.pairs::<String, String>() {
            headers.push(p?);
        }
    }
    let mut body = None;
    if let Some(v) = opts.get::<Option<Value>>("json")? {
        let j = lua_to_json(lua, v)?;
        headers.push(("content-type".into(), "application/json".into()));
        body = Some(serde_json::to_vec(&j).map_err(rt_err)?);
    } else if let Some(f) = opts.get::<Option<Table>>("form")? {
        let mut pairs = vec![];
        for p in f.pairs::<String, String>() {
            pairs.push(p?);
        }
        headers.push(("content-type".into(), "application/x-www-form-urlencoded".into()));
        body = Some(url::form_urlencoded::Serializer::new(String::new()).extend_pairs(pairs).finish().into_bytes());
    } else if let Some(b) = opts.get::<Option<mlua::LuaString>>("body")? {
        body = Some(b.as_bytes().to_vec());
    }
    let timeout = opts.get::<Option<f64>>("timeout_ms")?.map(|ms| Duration::from_millis(ms as u64));
    let header_timeout = opts.get::<Option<f64>>("header_timeout_ms")?.map(|ms| Duration::from_millis(ms as u64));
    let fresh = opts.get::<Option<bool>>("fresh")?.unwrap_or(false);
    let proxy = match opts.get::<Option<String>>("proxy")? {
        Some(p) if !p.trim().is_empty() => Some(normalize_explicit_proxy(&p)?),
        _ => None,
    };
    let route = Route {
        proxy,
        connect_timeout_ms: opts.get::<Option<f64>>("connect_timeout_ms")?.filter(|ms| *ms > 0.0).map(|ms| ms as u64),
    };
    let redirect = match opts.get::<Option<String>>("redirect")?.as_deref().unwrap_or("follow") {
        "follow" => Redirect::Follow,
        "manual" => Redirect::Manual,
        "same-origin" => Redirect::SameOrigin,
        _ => return Err(rt_err("redirect must be follow, manual, or same-origin")),
    };
    let max_redirects = opts.get::<Option<usize>>("max_redirects")?.unwrap_or(MAX_REDIRECTS);
    Ok(Parts { method, headers, body, timeout, header_timeout, fresh, route, redirect, max_redirects })
}

fn builder(
    c: &reqwest::Client,
    p: &Parts,
    url: &str,
    method: reqwest::Method,
    body: bool,
    strip_credentials: bool,
) -> reqwest::RequestBuilder {
    let mut rb = c.request(method, url);
    for (k, v) in &p.headers {
        if strip_credentials
            && matches!(k.to_ascii_lowercase().as_str(), "authorization" | "cookie" | "proxy-authorization")
        {
            continue;
        }
        rb = rb.header(k, v);
    }
    if body && let Some(b) = &p.body {
        rb = rb.body(b.clone());
    }
    if let Some(t) = p.timeout {
        rb = rb.timeout(t);
    }
    rb
}

const MAX_REDIRECTS: usize = 10;

fn normalize_explicit_proxy(raw: &str) -> mlua::Result<String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("socks") {
        let safe = mare_shared::redact::redact_str(trimmed);
        return Err(rt_err(format!("proxy {safe}: SOCKS proxies are not supported — use an HTTP or HTTPS proxy")));
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| {
        let safe_p = mare_shared::redact::redact_str(trimmed);
        let safe_e = mare_shared::redact::redact_str(&e.to_string());
        rt_err(format!("invalid proxy {safe_p}: {safe_e}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        let safe_p = mare_shared::redact::redact_str(trimmed);
        return Err(rt_err(format!("invalid proxy {safe_p}: must be an http:// or https:// URL with a host")));
    }
    let canonical = parsed.as_str().to_string();
    if canonical.parse::<http::Uri>().is_err() {
        let safe_p = mare_shared::redact::redact_str(trimmed);
        return Err(rt_err(format!("invalid proxy {safe_p}: cannot parse as proxy URI")));
    }
    Ok(canonical)
}

#[derive(Clone)]
struct ResolvedProxy {
    url: String,
    scheme: String,
    host: String,
    port: u16,
    basic_auth: Option<String>,
}

impl ResolvedProxy {
    fn connect_addr(&self) -> String {
        let host = self.host.trim_start_matches('[').trim_end_matches(']');
        if host.contains(':') { format!("[{host}]:{}", self.port) } else { format!("{host}:{}", self.port) }
    }

    fn from_intercept(intercept: hyper_util::client::proxy::matcher::Intercept) -> Result<Self, String> {
        let uri = intercept.uri();
        let scheme = uri.scheme_str().ok_or_else(|| "proxy URI missing scheme".to_string())?.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https") {
            return Err(format!("unsupported proxy scheme `{scheme}`"));
        }
        let host = uri.host().ok_or_else(|| "proxy URI missing host".to_string())?.to_string();
        let port = uri.port_u16().unwrap_or(if scheme == "https" { 443 } else { 80 });
        let basic_auth = intercept.basic_auth().and_then(|v| v.to_str().ok()).map(str::to_string);
        Ok(Self { url: uri.to_string(), scheme, host, port, basic_auth })
    }
}

/// Resolve the proxy for `url` once so authorization and the actual connection share the exact same
/// normalized routing decision. Fails closed if routing cannot be determined.
fn resolve_proxy_for_url(url: &url::Url, explicit_proxy: Option<&str>) -> Result<Option<ResolvedProxy>, String> {
    let uri = url.as_str().parse::<http::Uri>().map_err(|e| format!("invalid request URI for proxy routing: {e}"))?;
    let intercept = if let Some(p) = explicit_proxy {
        let canonical = normalize_explicit_proxy(p).map_err(|e| e.to_string())?;
        let no_proxy = std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")).unwrap_or_default();
        let matcher_no_bypass =
            hyper_util::client::proxy::matcher::Matcher::builder().http(&canonical).https(&canonical).build();
        if matcher_no_bypass.intercept(&uri).is_none() {
            return Err(format!(
                "unable to determine proxy route for explicit proxy {}",
                mare_shared::redact::redact_str(&canonical)
            ));
        }
        let matcher = hyper_util::client::proxy::matcher::Matcher::builder()
            .http(&canonical)
            .https(&canonical)
            .no(no_proxy)
            .build();
        matcher.intercept(&uri)
    } else {
        hyper_util::client::proxy::matcher::Matcher::from_env().intercept(&uri)
    };
    intercept.map(ResolvedProxy::from_intercept).transpose()
}

fn build_reqwest_proxy(rp: &ResolvedProxy) -> mlua::Result<reqwest::Proxy> {
    let mut proxy = reqwest::Proxy::all(rp.url.as_str())
        .map_err(|e| rt_err(format!("invalid proxy: {}", mare_shared::redact::redact_str(&e.to_string()))))?
        .no_proxy(None);
    if let Some(auth) = &rp.basic_auth {
        let val =
            reqwest::header::HeaderValue::from_str(auth).map_err(|_| rt_err("invalid proxy authorization header"))?;
        proxy = proxy.custom_http_auth(val);
    }
    Ok(proxy)
}

struct ShimGuard(CancellationToken);

impl Drop for ShimGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn start_pinned_proxy_shim(
    upstream: ResolvedProxy,
    target_host: String,
    target_port: u16,
    addrs: Vec<std::net::SocketAddr>,
    cancel: Option<CancellationToken>,
) -> std::io::Result<(u16, ShimGuard)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let stop = CancellationToken::new();
    let stop_child = stop.clone();
    tokio::spawn(async move {
        loop {
            let sock = tokio::select! {
                res = listener.accept() => match res {
                    Ok((s, _)) => s,
                    Err(_) => break,
                },
                _ = stop_child.cancelled() => break,
                _ = async {
                    match &cancel {
                        Some(t) => t.cancelled().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    stop_child.cancel();
                    break;
                }
            };
            let upstream = upstream.clone();
            let target_host = target_host.clone();
            let addrs = addrs.clone();
            let stop_conn = stop_child.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = stop_conn.cancelled() => {}
                    _ = handle_pinned_proxy_conn(sock, &upstream, &target_host, target_port, &addrs) => {}
                }
            });
        }
    });
    Ok((port, ShimGuard(stop)))
}

async fn read_http_head(stream: &mut tokio::net::TcpStream) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "unexpected EOF reading HTTP head"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let end = pos + 4;
            let leftover = buf.split_off(end);
            return Ok((buf, leftover));
        }
        if buf.len() > 16 * 1024 {
            return Err(std::io::Error::other("HTTP head too large"));
        }
    }
}

async fn handle_pinned_proxy_conn(
    mut client: tokio::net::TcpStream,
    upstream: &ResolvedProxy,
    target_host: &str,
    target_port: u16,
    addrs: &[std::net::SocketAddr],
) -> std::io::Result<()> {
    let (head_bytes, leftover) = read_http_head(&mut client).await?;
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    match req.parse(&head_bytes) {
        Ok(httparse::Status::Complete(_)) => {}
        _ => {
            let _ =
                client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            return Ok(());
        }
    }
    let method = req.method.unwrap_or("");
    let path = req.path.unwrap_or("");
    let expected_host = crate::netauth::normalize_host(target_host);

    if method.eq_ignore_ascii_case("CONNECT") {
        let (req_host, req_port) = if let Some(rest) = path.strip_prefix('[') {
            match rest.split_once("]:") {
                Some((h, p)) => (h, p.parse::<u16>().ok()),
                None => (path, None),
            }
        } else if let Some((h, p)) = path.rsplit_once(':') {
            (h, p.parse::<u16>().ok())
        } else {
            (path, None)
        };
        if crate::netauth::normalize_host(req_host) != expected_host || req_port != Some(target_port) {
            let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            return Ok(());
        }
        let mut up = match crate::netproxy::connect_via_http_proxy_pinned(
            &upstream.connect_addr(),
            upstream.basic_auth.as_deref(),
            addrs,
        )
        .await
        {
            Ok(s) => s,
            Err(_) => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                return Ok(());
            }
        };
        client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
        if !leftover.is_empty() {
            up.write_all(&leftover).await?;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
        return Ok(());
    }

    let Ok(u) = url::Url::parse(path) else {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        return Ok(());
    };
    let req_host = u.host_str().unwrap_or_default();
    if crate::netauth::normalize_host(req_host) != expected_host || u.port_or_known_default() != Some(target_port) {
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        return Ok(());
    }
    let origin_path = match u.query() {
        Some(q) => format!("{}?{}", u.path(), q),
        None => u.path().to_string(),
    };
    let mut up = match crate::netproxy::connect_via_http_proxy_pinned(
        &upstream.connect_addr(),
        upstream.basic_auth.as_deref(),
        addrs,
    )
    .await
    {
        Ok(s) => s,
        Err(_) => {
            let _ =
                client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            return Ok(());
        }
    };
    let mut out = format!("{method} {origin_path} HTTP/1.1\r\n");
    let mut has_conn = false;
    for h in req.headers.iter() {
        if h.name.eq_ignore_ascii_case("proxy-connection") || h.name.eq_ignore_ascii_case("proxy-authorization") {
            continue;
        }
        if h.name.eq_ignore_ascii_case("connection") {
            has_conn = true;
            out.push_str("Connection: close\r\n");
            continue;
        }
        let val = String::from_utf8_lossy(h.value);
        out.push_str(h.name);
        out.push_str(": ");
        out.push_str(&val);
        out.push_str("\r\n");
    }
    if !has_conn {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    up.write_all(out.as_bytes()).await?;
    if !leftover.is_empty() {
        up.write_all(&leftover).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
    Ok(())
}

/// A tool call with a restricted network (SPEC §3.6 part 2.5): every hop — the first request and
/// each redirect — goes through the shared authorization layer ([`crate::netauth`]): host rules
/// and approval, DNS, private/loopback check on every resolved address; the connection is then
/// pinned to exactly the addresses that passed (`resolve_to_addrs` for direct connections, or
/// pinned-IP `CONNECT` through an HTTP proxy when `allow_local = false`).
async fn send_authorized(
    lua: &Lua,
    a: &crate::exec_ctx::Active,
    np: &crate::netauth::NetPolicy,
    p: &Parts,
    url: &str,
    tok: &Option<CancellationToken>,
    deadline: Option<tokio::time::Instant>,
) -> mlua::Result<(reqwest::Response, Option<ShimGuard>)> {
    let mut url = url::Url::parse(url)
        .map_err(|e| rt_err(format!("invalid url {}: {e}", mare_shared::redact::redact_str(url))))?;
    let mut method = p.method.clone();
    let mut with_body = true;
    let first_host = url.host_str().unwrap_or_default().to_string();
    let first_origin = url.origin();
    let approver = crate::netauth::approver(lua);
    for hop in 0..=p.max_redirects {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(rt_err(format!(
                "sandbox: unsupported URL scheme `{}` under a restricted network",
                url.scheme()
            )));
        }
        let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_string();
        let port = url.port_or_known_default().unwrap_or(80);
        let resolved_proxy = resolve_proxy_for_url(&url, p.route.proxy.as_deref()).map_err(rt_err)?;
        if let Some(rp) = &resolved_proxy {
            check_offline_proxy(&rp.url).map_err(rt_err)?;
        }
        let route = match &resolved_proxy {
            None => crate::netauth::ProxyRoute::Direct,
            Some(rp) if crate::netauth::is_local_proxy_host(&rp.host) => crate::netauth::ProxyRoute::LocalProxy,
            Some(_) => crate::netauth::ProxyRoute::RemoteProxy,
        };
        let fake_ip_mode = match crate::netauth::fake_ip_mode_from_lua(lua) {
            crate::netauth::FakeIpMode::Off => crate::netauth::FakeIpMode::Off,
            crate::netauth::FakeIpMode::Auto => np.fake_ip,
        };
        let auth_fut = np.authorize_target(&host, port, approver.as_ref(), route, fake_ip_mode);
        let auth_res = match deadline {
            Some(dl) => {
                let remaining = dl
                    .checked_duration_since(tokio::time::Instant::now())
                    .ok_or_else(|| rt_err(format!("{TRANSPORT}request timed out")))?;
                match tokio::time::timeout(remaining, cancellable(tok, auth_fut)).await {
                    Ok(res) => res?,
                    Err(_) => return Err(rt_err(format!("{TRANSPORT}request timed out"))),
                }
            }
            None => cancellable(tok, auth_fut).await?,
        };
        let target = match auth_res {
            Ok(t) => t,
            Err(reason) => return Err(crate::exec_ctx::deny_network(lua, a, &host, &reason)),
        };
        if let crate::netauth::AuthTarget::Pinned(addrs) = &target
            && offline_guard_active()
            && addrs.iter().any(|sa| !sa.ip().is_loopback())
        {
            return Err(rt_err(format!(
                "offline test guard: {host} resolved to a non-loopback address; tests stay off the network"
            )));
        }
        let mut cb = base_builder().map_err(rt_err)?.no_proxy().redirect(reqwest::redirect::Policy::none());
        if let Some(ms) = p.route.connect_timeout_ms {
            cb = cb.connect_timeout(Duration::from_millis(ms));
        }
        if p.fresh {
            cb = cb.pool_max_idle_per_host(0);
        }
        let mut shim_guard = None;
        match (&resolved_proxy, &target) {
            (None, crate::netauth::AuthTarget::Pinned(addrs)) => {
                cb = cb.resolve_to_addrs(&host, addrs);
            }
            (None, crate::netauth::AuthTarget::ViaLocalProxyByName) => {
                return Err(crate::exec_ctx::deny_network(lua, a, &host, "invalid direct proxy route"));
            }
            (Some(rp), crate::netauth::AuthTarget::ViaLocalProxyByName) => {
                check_offline_url(url.as_str()).map_err(rt_err)?;
                cb = cb.proxy(build_reqwest_proxy(rp)?);
            }
            (Some(rp), crate::netauth::AuthTarget::Pinned(addrs)) if !np.allows_local() => {
                // Explicit fail-closed limitation: pinned-IP CONNECT shim only speaks plain HTTP to
                // the upstream proxy (`https://` upstream proxies cannot be pinned when
                // `allow_local = false`).
                if rp.scheme != "http" {
                    return Err(crate::exec_ctx::deny_network(
                        lua,
                        a,
                        &host,
                        &format!(
                            "proxy scheme `{}` cannot be pinned when allow_local = false (use an http:// proxy)",
                            rp.scheme
                        ),
                    ));
                }
                let (shim_port, guard) =
                    start_pinned_proxy_shim(rp.clone(), host.clone(), port, addrs.clone(), tok.clone())
                        .await
                        .map_err(rt_err)?;
                shim_guard = Some(guard);
                let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{shim_port}"))
                    .map_err(|e| rt_err(e.to_string()))?
                    .no_proxy(None);
                cb = cb.proxy(proxy).pool_max_idle_per_host(0);
            }
            (Some(rp), crate::netauth::AuthTarget::Pinned(_)) => {
                cb = cb.proxy(build_reqwest_proxy(rp)?);
            }
        }
        let client = build_client(cb).map_err(rt_err)?;
        // credentials never follow a cross-host redirect
        let mut rb = builder(&client, p, url.as_str(), method.clone(), with_body, host != first_host);
        if let Some(deadline) = deadline {
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .ok_or_else(|| rt_err("transport: request timed out during redirects"))?;
            rb = rb.timeout(remaining);
        }
        crate::exec_gate::check_unpoisoned(lua)?;
        let resp = send(rb, p, tok).await?;
        let status = resp.status();
        if p.redirect == Redirect::Manual || !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok((resp, shim_guard));
        }
        let Some(loc) = resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()) else {
            return Ok((resp, shim_guard));
        };
        let next = url
            .join(loc)
            .map_err(|e| rt_err(format!("bad redirect location {}: {e}", mare_shared::redact::redact_str(loc))))?;
        url = next;
        if url.host_str().unwrap_or_default() != first_host {
            strip_userinfo(&mut url);
        }
        if hop == p.max_redirects {
            return Err(rt_err(format!("too many redirects (> {})", p.max_redirects)));
        }
        if p.redirect == Redirect::SameOrigin && url.origin() != first_origin {
            return Err(rt_err("cross-origin redirect blocked"));
        }
        // 303 (and 301/302 for non-GET, as browsers do) switch to GET without a body
        if status == reqwest::StatusCode::SEE_OTHER
            || (matches!(status.as_u16(), 301 | 302)
                && method != reqwest::Method::GET
                && method != reqwest::Method::HEAD)
        {
            method = reqwest::Method::GET;
            with_body = false;
        }
    }
    unreachable!("redirect loop returns at its hop limit")
}

/// request{url, method="GET", headers={}, body=string, json=table, form=table, timeout_ms, cancel,
/// header_timeout_ms, idle_timeout_ms, fresh, proxy, connect_timeout_ms, sse_max_line_bytes,
/// sse_max_event_bytes, redirect="follow"|"manual"|"same-origin", max_redirects=10}
/// -> Response (status/url/ok/headers fields; read/text/json/next_event methods). `authz` = the
/// calling tool's context when its network is restricted (checked per hop, pinned).
async fn request(lua: Lua, opts: Table, authz: Option<crate::exec_ctx::Active>) -> mlua::Result<Response> {
    let url: String = opts.get("url")?;
    let p = parts(&lua, &opts)?;
    let tok = opt_token(&Some(opts.clone()));
    let deadline = p.timeout.map(|timeout| tokio::time::Instant::now() + timeout);
    let recording = crate::http_record::snapshot(p.method.as_str(), &url, &p.headers, p.body.as_deref());
    let (resp, shim_guard) = match &authz {
        Some(a) => {
            let crate::ossandbox::Network::Proxy(np) = &a.policy.network else { unreachable!() };
            send_authorized(&lua, a, np, &p, &url, &tok, deadline).await?
        }
        None => {
            let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
            check_offline_url(&url).map_err(rt_err)?;
            check_offline_proxy_for_url_with(&url, p.route.proxy.as_deref(), &env).map_err(rt_err)?;
            let fresh;
            let c = if p.route != Route::default() || p.redirect != Redirect::Follow || p.max_redirects != MAX_REDIRECTS
            {
                fresh = route_client(&p.route, p.redirect, p.max_redirects, p.fresh)?;
                &fresh
            } else if p.fresh {
                fresh = fresh_client()?;
                &fresh
            } else {
                client()?
            };
            let rb = builder(c, &p, &url, p.method.clone(), true, false);
            crate::exec_gate::check_unpoisoned(&lua)?;
            (send(rb, &p, &tok).await?, None)
        }
    };
    let mut final_url = resp.url().clone();
    strip_userinfo(&mut final_url);
    let url = final_url.to_string();
    let status = resp.status().as_u16();
    let headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_ascii_lowercase(), v.to_str().unwrap_or("").to_string()))
        .collect();
    let idle =
        opts.get::<Option<f64>>("idle_timeout_ms")?.filter(|ms| *ms > 0.0).map(|ms| Duration::from_millis(ms as u64));
    let cap = |k: &str, d: usize| -> mlua::Result<usize> {
        Ok(opts.get::<Option<f64>>(k)?.filter(|n| *n >= 1.0).map_or(d, |n| n as usize))
    };
    let caps = SseCaps {
        line: cap("sse_max_line_bytes", sse::DEFAULT_CAP)?,
        event: cap("sse_max_event_bytes", sse::DEFAULT_CAP)?,
    };
    let last_activity = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let mut raw_stream: ByteStream =
        Box::pin(GuardedStream { inner: Box::pin(resp.bytes_stream()), _guard: shim_guard });
    if let Some(req) = recording {
        raw_stream = crate::http_record::tee(req, status, &headers, raw_stream);
    }
    Ok(Response {
        status,
        url,
        headers,
        body: AsyncMutex::new(Some(stamped(raw_stream, last_activity.clone()))),
        sse: AsyncMutex::new(None),
        close_token: tok.as_ref().map_or_else(CancellationToken::new, CancellationToken::child_token),
        bad_utf8: Default::default(),
        caps,
        idle,
        deadline,
        last_activity,
    })
}

const OK_HTML: &str = "<!doctype html><html><body style=\"font-family:system-ui;padding:3em\"><h2>Login complete</h2><p>You can close this window and return to mare.</p></body></html>";

/// listen_once{port | ports = {p1, p2, …}, path="/", host="127.0.0.1", timeout_ms, on_bound}
/// -> {path, query={...}, port} | nil, err. With `ports` the first free one is used (an OAuth
/// callback with a fallback port, Codex login/src/server.rs); `on_bound(port)` runs once it is
/// listening, before the first connection (so the caller can build the redirect URL).
async fn listen_once(lua: Lua, opts: Table) -> mlua::Result<mlua::MultiValue> {
    let ports: Vec<u16> = match opts.get::<Option<Vec<u16>>>("ports")? {
        Some(p) if !p.is_empty() => p,
        _ => vec![opts.get("port")?],
    };
    let host: String = opts.get::<Option<String>>("host")?.unwrap_or_else(|| "127.0.0.1".into());
    let want_path: Option<String> = opts.get("path")?;
    let timeout = opts.get::<Option<f64>>("timeout_ms")?.unwrap_or(300_000.0);
    let on_bound: Option<mlua::Function> = opts.get("on_bound")?;
    let tok = opt_token(&Some(opts.clone()));
    let mut bound = None;
    let mut errors = vec![];
    for port in &ports {
        match tokio::net::TcpListener::bind((host.as_str(), *port)).await {
            Ok(l) => {
                bound = Some((l, *port));
                break;
            }
            Err(e) => errors.push(format!("{host}:{port}: {e}")),
        }
    }
    let Some((listener, port)) = bound else {
        return mare_shared::lua::nil_err(&lua, format!("cannot listen on {}", errors.join("; ")));
    };
    if let Some(f) = on_bound {
        f.call_async::<()>(port).await?;
    }
    let fut = async {
        loop {
            let (mut sock, _) = listener.accept().await?;
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await?;
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let target = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/").to_string();
            let parsed = url::Url::parse(&format!("http://localhost{target}")).ok();
            let path = parsed.as_ref().map(|u| u.path().to_string()).unwrap_or_default();
            if let Some(w) = &want_path
                && &path != w
            {
                let _ =
                    sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                continue;
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                OK_HTML.len(),
                OK_HTML
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let query: Vec<(String, String)> = parsed
                .map(|u| u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
                .unwrap_or_default();
            return Ok::<_, std::io::Error>((path, query));
        }
    };
    let res = tokio::time::timeout(Duration::from_millis(timeout as u64), cancellable(&tok, fut)).await;
    match res {
        Ok(Ok(Ok((path, query)))) => {
            let t = lua.create_table()?;
            t.set("path", path)?;
            t.set("port", port)?;
            let q = lua.create_table()?;
            for (k, v) in query {
                q.set(k, v)?;
            }
            t.set("query", q)?;
            Ok(mlua::MultiValue::from_vec(vec![Value::Table(t)]))
        }
        Ok(Ok(Err(e))) => mare_shared::lua::nil_err(&lua, e),
        Ok(Err(e)) => mare_shared::lua::nil_err(&lua, e),
        Err(_) => mare_shared::lua::nil_err(&lua, "timed out"),
    }
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // inside a tool call with a restricted network, every hop is authorized and pinned by the
    // shared network layer (SPEC §3.6 part 2.5); outside tool calls / with an open network the
    // request goes out as asked. The context is captured before the first await.
    t.set(
        "request",
        lua.create_async_function(|lua, opts: Table| {
            let barrier = crate::exec_gate::check_unpoisoned(&lua);
            let authz = crate::exec_ctx::active(&lua)
                .map(|a| a.filter(|a| matches!(a.policy.network, crate::ossandbox::Network::Proxy(_))));
            async move {
                barrier?;
                request(lua, opts, authz?).await
            }
        })?,
    )?;
    t.set(
        "listen_once",
        lua.create_async_function(|lua, opts: Table| {
            let pre = crate::exec_ctx::check(&lua, "network", "localhost");
            async move {
                pre?;
                listen_once(lua, opts).await
            }
        })?,
    )?;
    // retry_after(headers) -> ms | nil: `retry-after-ms`, `Retry-After` seconds or HTTP date
    t.set(
        "retry_after",
        lua.create_function(|_, h: Table| {
            let pairs: Vec<(String, String)> = h.pairs::<String, String>().collect::<mlua::Result<_>>()?;
            Ok(retry_after_ms(&pairs))
        })?,
    )?;
    t.set(
        "url_encode",
        lua.create_function(|_, s: String| Ok(url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>()))?,
    )?;
    // build_url(base, {k=v}) -> string
    t.set(
        "build_url",
        lua.create_function(|_, (base, q): (String, Option<Table>)| {
            let mut u = url::Url::parse(&base).map_err(rt_err)?;
            if let Some(q) = q {
                let mut pairs: Vec<(String, String)> = q.pairs::<String, String>().collect::<mlua::Result<_>>()?;
                pairs.sort();
                u.query_pairs_mut().extend_pairs(pairs);
            }
            Ok(u.to_string())
        })?,
    )?;
    crate::ws::install(lua, &t)?;
    crate::http_serve::install(lua, &t)?;
    mare.set("http", t)?;
    let _ = lua.null();
    let _ = LuaSerdeExt::null(lua);
    Ok(())
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
