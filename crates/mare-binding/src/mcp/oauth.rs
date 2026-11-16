//! OAuth for streamable-HTTP MCP servers: the file-backed credential store and the loopback
//! browser login. Shape after Codex `codex-rs/rmcp-client` (`oauth.rs`, `perform_oauth_login.rs`,
//! Apache-2.0 — see THIRD_PARTY_NOTICES.md); options after pi `docs/mcp.md` "Authenticate with
//! OAuth" (MIT).
//!
//! Credentials are keyed by server name **and** a hash of its URL (Codex `oauth.rs`
//! `compute_store_key`): when a server's URL changes the old token is never sent to the new
//! address. Files from before (`<name>.json`, name only) are ignored and removed on logout.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, AuthorizationRequest, AuthorizationSession,
    CredentialStore, StoredCredentials,
};
use sha2::Digest;
use tokio::sync::{Mutex, mpsc};

/// OAuth options of one server (`oauth = { ... }` in the config).
#[derive(Debug, Clone, Default)]
pub(crate) struct OAuthOpts {
    pub scopes: Vec<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub client_name: Option<String>,
    pub callback_port: Option<u16>,
    pub auth_server_metadata_url: Option<String>,
}

impl OAuthOpts {
    pub(crate) fn from_json(v: Option<&serde_json::Value>) -> Self {
        let Some(v) = v.and_then(|v| v.as_object()) else { return Self::default() };
        let s = |keys: &[&str]| {
            keys.iter().find_map(|k| v.get(*k).and_then(|x| x.as_str()).filter(|x| !x.is_empty()).map(str::to_string))
        };
        let scopes = match v.get("scopes").or_else(|| v.get("scope")) {
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
            Some(serde_json::Value::String(s)) => s.split_whitespace().map(str::to_string).collect(),
            _ => vec![],
        };
        Self {
            scopes,
            client_id: s(&["client_id", "clientId"]),
            client_secret: s(&["client_secret", "clientSecret"]),
            client_name: s(&["client_name", "clientName"]),
            callback_port: ["callback_port", "callbackPort"]
                .iter()
                .find_map(|k| v.get(*k).and_then(|x| x.as_u64()))
                .and_then(|p| u16::try_from(p).ok()),
            auth_server_metadata_url: s(&["auth_server_metadata_url", "authServerMetadataUrl"]),
        }
    }
}

fn safe_name(key: &str) -> String {
    key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

/// `<state>/mcp-oauth/<name>-<sha256(url)[..16]>.json`
pub(crate) fn oauth_file(key: &str, url: &str) -> PathBuf {
    let h = sha2::Sha256::digest(url.trim_end_matches('/').as_bytes());
    let hex: String = h.iter().take(8).map(|b| format!("{b:02x}")).collect();
    mare_shared::paths::state_dir().join("mcp-oauth").join(format!("{}-{hex}.json", safe_name(key)))
}

/// The pre-URL-hash file of `key` (never read; removed on logout).
pub(crate) fn legacy_oauth_file(key: &str) -> PathBuf {
    mare_shared::paths::state_dir().join("mcp-oauth").join(format!("{}.json", safe_name(key)))
}

/// Forget the tokens of `key` at `url` (and the legacy name-only file). True when any existed.
pub(crate) fn logout(key: &str, url: Option<&str>) -> std::io::Result<bool> {
    let mut any = false;
    let mut paths = vec![legacy_oauth_file(key)];
    if let Some(u) = url {
        paths.push(oauth_file(key, u));
    }
    for p in paths {
        match std::fs::remove_file(&p) {
            Ok(()) => any = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(any)
}

pub(crate) struct FileCredentialStore(pub PathBuf);

#[async_trait::async_trait]
impl CredentialStore for FileCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        match tokio::fs::read(&self.0).await {
            Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| AuthError::InternalError(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AuthError::InternalError(e.to_string())),
        }
    }
    async fn save(&self, c: StoredCredentials) -> Result<(), AuthError> {
        let data = serde_json::to_vec_pretty(&c).map_err(|e| AuthError::InternalError(e.to_string()))?;
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || write_private(&path, &data))
            .await
            .map_err(|e| AuthError::InternalError(e.to_string()))?
            .map_err(|e| AuthError::InternalError(e.to_string()))
    }
    async fn clear(&self) -> Result<(), AuthError> {
        match tokio::fs::remove_file(&self.0).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(AuthError::InternalError(e.to_string())),
        }
    }
}

/// Atomic 0600 write (random-named temp, 0600 from creation → fsync → rename), in a 0700 directory
/// (Windows: private DACLs, `mare_shared::private`)
pub(crate) fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    mare_shared::private::create_dir_all(dir)?;
    mare_shared::paths::write_atomic(path, data, Some(0o600))
}

fn is_loopback(url: &str) -> bool {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(crate::http::is_loopback_host)).unwrap_or(false)
}

/// The metadata document at a configured `auth_server_metadata_url` (pi `authServerMetadataUrl`:
/// used instead of discovery; HTTPS unless loopback).
async fn fetch_metadata(url: &str, enforce_offline: bool) -> Result<AuthorizationMetadata, String> {
    if !url.starts_with("https://") && !is_loopback(url) {
        return Err(format!("auth_server_metadata_url must use https: {}", mare_shared::redact::redact_str(url)));
    }
    if enforce_offline {
        crate::http::check_offline_url(url)?;
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        crate::http::check_offline_proxy_for_url_with(url, None, &env)?;
    }
    let http = crate::http::build_client(crate::http::base_builder()?)?;
    let resp = http.get(url).send().await.map_err(|e| format!("authorization server metadata: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("authorization server metadata: HTTP {}", resp.status()));
    }
    resp.json::<AuthorizationMetadata>().await.map_err(|e| format!("authorization server metadata: {e}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthManagerMode {
    Default,
    #[cfg(test)]
    ProductionPathNoOfflineGuard,
}

pub(crate) async fn auth_manager_with_mode(
    url: &str,
    key: &str,
    opts: &OAuthOpts,
    mode: AuthManagerMode,
) -> Result<AuthorizationManager, String> {
    let enforce_offline = match mode {
        AuthManagerMode::Default => crate::http::offline_guard_active(),
        #[cfg(test)]
        AuthManagerMode::ProductionPathNoOfflineGuard => false,
    };
    if enforce_offline {
        crate::http::check_offline_url(url)?;
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        crate::http::check_offline_proxy_for_url_with(url, None, &env)?;
    }
    // a local development server is on a private address by definition; otherwise rmcp's default
    // refuses metadata/token endpoints that resolve to private ranges
    let mut m = if is_loopback(url) {
        AuthorizationManager::new_allowing_private_addresses(url).await
    } else {
        AuthorizationManager::new(url).await
    }
    .map_err(|e| e.to_string())?;
    // Only swap in mare's offline-guarded reqwest client when the test offline guard is active;
    // in production, preserve rmcp's built-in MetadataAddressResolver and OAuthHttpRedirectPolicy::Stop.
    if enforce_offline {
        let http = crate::http::build_client(crate::http::base_builder()?)?;
        m.with_client(http).map_err(|e| e.to_string())?;
    }
    m.set_credential_store(FileCredentialStore(oauth_file(key, url)));
    if let Some(meta) = &opts.auth_server_metadata_url {
        m.set_metadata(fetch_metadata(meta, enforce_offline).await?);
    }
    Ok(m)
}

pub(crate) async fn auth_manager(url: &str, key: &str, opts: &OAuthOpts) -> Result<AuthorizationManager, String> {
    auth_manager_with_mode(url, key, opts, AuthManagerMode::Default).await
}

// ---- the loopback callback --------------------------------------------------------------

/// What the browser sent to the redirect URI: the full URL, or the server's `error=`.
#[derive(Debug, PartialEq)]
pub(crate) enum Callback {
    Url(String),
    Error(String),
    Other,
}

fn query_param(query: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

/// Parse one HTTP request head (`GET /callback?code=… HTTP/1.1`). `base` is the redirect URI's
/// origin (`http://127.0.0.1:port`).
pub(crate) fn parse_callback(head: &str, base: &str, path_prefix: &str) -> Callback {
    let line = head.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let (Some(_method), Some(target)) = (parts.next(), parts.next()) else { return Callback::Other };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != path_prefix {
        return Callback::Other;
    }
    if let Some(err) = query_param(query, "error") {
        let desc = query_param(query, "error_description").map(|d| format!(": {d}")).unwrap_or_default();
        return Callback::Error(format!("the authorization server refused the login ({err}{desc})"));
    }
    Callback::Url(format!("{base}{target}"))
}

/// Read a request head: until the blank line, at most 64 KiB, at most 10 s.
async fn read_head(sock: &mut tokio::net::TcpStream) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt;
    const MAX: usize = 64 * 1024;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let read = async {
        loop {
            let n = sock.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.windows(2).any(|w| w == b"\n\n") || buf.len() >= MAX {
                break;
            }
        }
        Ok::<_, std::io::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "callback request timed out"))??;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn respond(sock: &mut tokio::net::TcpStream, status: &str, body: &str) {
    use tokio::io::AsyncWriteExt;
    let _ = sock
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await;
}

/// A started login: the session and the callback listeners (127.0.0.1 and ::1).
type Pending = (AuthorizationSession, Vec<tokio::net::TcpListener>);

pub struct OAuthLogin {
    pub(crate) url: String,
    pub(crate) redirect: String,
    state: Arc<Mutex<Option<Pending>>>,
    paste_tx: mpsc::UnboundedSender<String>,
    paste_rx: Arc<Mutex<mpsc::UnboundedReceiver<String>>>,
}

/// Start a login: listen on 127.0.0.1 and ::1 (same port; `callback_port` when configured),
/// discover (or take the configured) authorization server metadata, and build the URL to open.
pub(crate) async fn begin(server_url: String, key: String, opts: OAuthOpts) -> Result<OAuthLogin, String> {
    crate::http::check_offline_url(&server_url)?;
    let port = opts.callback_port.unwrap_or(0);
    let v4 = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("cannot listen on 127.0.0.1:{port} for the OAuth callback: {e}"))?;
    let port = v4.local_addr().map_err(|e| e.to_string())?.port();
    let mut listeners = vec![v4];
    if let Ok(v6) = tokio::net::TcpListener::bind(("::1", port)).await {
        listeners.push(v6);
    }
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let mut manager = auth_manager(&server_url, &key, &opts).await?;
    if opts.auth_server_metadata_url.is_none() {
        let meta = manager.resolve_metadata().await.map_err(|e| e.to_string())?;
        manager.set_metadata(meta.metadata);
    }
    let mut req = AuthorizationRequest::new(redirect.clone())
        .with_client_name(opts.client_name.clone().unwrap_or_else(|| "mare".into()));
    if !opts.scopes.is_empty() {
        req = req.with_scopes(opts.scopes.clone());
    }
    if let Some(id) = &opts.client_id {
        req = req.with_preregistered_client(id.clone());
    }
    if let Some(s) = &opts.client_secret {
        req = req.with_client_secret(s.clone());
    }
    let session = AuthorizationSession::new(manager, req).await.map_err(|(_, e)| e.to_string())?;
    let url = session.get_authorization_url().to_string();
    let (paste_tx, paste_rx) = mpsc::unbounded_channel();
    Ok(OAuthLogin {
        url,
        redirect,
        state: Arc::new(Mutex::new(Some((session, listeners)))),
        paste_tx,
        paste_rx: Arc::new(Mutex::new(paste_rx)),
    })
}

impl OAuthLogin {
    /// The redirected URL pasted by the user (browser on another machine, e.g. over SSH).
    pub(crate) fn paste(&self, url: String) {
        let _ = self.paste_tx.send(url);
    }

    /// Wait for the browser's redirect (either listener) or a pasted URL; exchange the code and
    /// store the tokens.
    pub(crate) async fn finish(&self, timeout: Duration) -> Result<(), String> {
        let Some((session, listeners)) = self.state.lock().await.take() else {
            return Err("this login was already finished".into());
        };
        let base = self.redirect.trim_end_matches("/callback").to_string();
        let mut paste = self.paste_rx.lock().await;
        let wait = async {
            loop {
                let accept = async {
                    match listeners.as_slice() {
                        [a] => a.accept().await,
                        [a, b, ..] => tokio::select! { r = a.accept() => r, r = b.accept() => r },
                        [] => std::future::pending().await,
                    }
                };
                tokio::select! {
                    pasted = paste.recv() => {
                        let Some(pasted) = pasted else { continue };
                        let pasted = pasted.trim().to_string();
                        let (head_path, query) = match url::Url::parse(&pasted) {
                            Ok(u) => (u.path().to_string(), u.query().unwrap_or("").to_string()),
                            Err(e) => return Err(format!("not a URL: {e}")),
                        };
                        let target = if query.is_empty() { head_path.clone() } else { format!("{head_path}?{query}") };
                        match parse_callback(&format!("GET {target} HTTP/1.1"), &base, "/callback") {
                            Callback::Url(u) => return session.handle_callback_url(&u).await.map(|_| ()).map_err(|e| e.to_string()),
                            Callback::Error(e) => return Err(e),
                            Callback::Other => return Err("the pasted URL isn't the /callback redirect".into()),
                        }
                    }
                    acc = accept => {
                        let (mut sock, _) = acc.map_err(|e| e.to_string())?;
                        let head = match read_head(&mut sock).await {
                            Ok(h) => h,
                            Err(_) => continue,
                        };
                        match parse_callback(&head, &base, "/callback") {
                            Callback::Other => {
                                respond(&mut sock, "404 Not Found", "").await;
                            }
                            Callback::Error(e) => {
                                respond(&mut sock, "400 Bad Request", &format!("mare: login failed — {e}")).await;
                                return Err(e);
                            }
                            Callback::Url(u) => {
                                let res = session.handle_callback_url(&u).await.map(|_| ()).map_err(|e| e.to_string());
                                let body = match &res {
                                    Ok(()) => "mare: logged in — you can close this window".to_string(),
                                    Err(e) => format!("mare: login failed — {e}"),
                                };
                                respond(&mut sock, if res.is_ok() { "200 OK" } else { "400 Bad Request" }, &body).await;
                                return res;
                            }
                        }
                    }
                }
            }
        };
        tokio::time::timeout(timeout, wait).await.map_err(|_| "timed out waiting for the browser login".to_string())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- shared by the production-path OAuth protection tests ------------------------------

    fn seed_store(
        dir: &tempfile::TempDir,
        name: &str,
    ) -> (FileCredentialStore, rmcp::transport::auth::OAuthTokenResponse) {
        let store = FileCredentialStore(dir.path().join("mcp-oauth").join(name));
        let token_resp: rmcp::transport::auth::OAuthTokenResponse =
            serde_json::from_str(r#"{"access_token":"old","token_type":"Bearer","refresh_token":"rt-1"}"#).unwrap();
        (store, token_resp)
    }

    fn error_chain(err: &dyn std::error::Error) -> String {
        let mut out = err.to_string();
        let mut cur = err.source();
        while let Some(s) = cur {
            out.push_str(": ");
            out.push_str(&s.to_string());
            cur = s.source();
        }
        out.to_ascii_lowercase()
    }

    /// A local OAuth endpoint (also used as an HTTP proxy: it answers by path): `/register` is
    /// accepted, anything else gets a token. Counts every connection.
    async fn token_fixture() -> (u16, Arc<std::sync::atomic::AtomicUsize>, tokio::task::JoinHandle<()>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let local_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let local_port = local_listener.local_addr().unwrap().port();
        let local_hits = Arc::new(AtomicUsize::new(0));
        let local_hits_srv = local_hits.clone();
        let local_srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = local_listener.accept().await else { break };
                local_hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.contains("/register") {
                    ("201 Created", r#"{"client_id":"bypassed-client","redirect_uris":["http://127.0.0.1/cb"]}"#)
                } else {
                    ("200 OK", r#"{"access_token":"bypassed","token_type":"Bearer"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        (local_port, local_hits, local_srv)
    }

    #[derive(Clone, Default)]
    struct WarnCapture(Arc<std::sync::Mutex<Vec<String>>>);
    struct MsgVisitor(String);
    impl tracing::field::Visit for MsgVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "message" {
                self.0 = value.to_string();
            }
        }
    }
    impl tracing::Subscriber for WarnCapture {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut v = MsgVisitor(String::new());
            event.record(&mut v);
            if !v.0.is_empty() {
                self.0.lock().unwrap().push(v.0);
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[tokio::test]
    async fn oauth_credentials_round_trip_through_a_private_file() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        mare_shared::private::testing::open_to_everyone(dir.path());
        let store = FileCredentialStore(dir.path().join("mcp-oauth").join("srv.json"));
        assert!(store.load().await.unwrap().is_none());
        store.save(StoredCredentials::new("client-1".into(), None, vec!["read".into()], Some(42))).await.unwrap();
        let back = store.load().await.unwrap().unwrap();
        assert_eq!(
            (back.client_id.as_str(), back.granted_scopes.as_slice()),
            ("client-1", ["read".to_string()].as_slice())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&store.0), 0o600);
            assert_eq!(mode(store.0.parent().unwrap()), 0o700);
        }
        #[cfg(windows)]
        for p in [&store.0, store.0.parent().unwrap()] {
            assert_eq!(mare_shared::private::check(p), Ok(()));
        }
        store.clear().await.unwrap();
        assert!(store.load().await.unwrap().is_none());
    }

    #[test]
    fn mcp_oauth_file_names_are_safe_and_keyed_by_url() {
        let p = oauth_file("../evil/name", "https://a.example/mcp");
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("___evil_name-") && name.ends_with(".json"), "{name}");
        // a different URL → a different file: the old token is never sent to the new address
        assert_ne!(oauth_file("srv", "https://a.example/mcp"), oauth_file("srv", "https://b.example/mcp"));
        // a trailing slash isn't a different server
        assert_eq!(oauth_file("srv", "https://a.example/mcp/"), oauth_file("srv", "https://a.example/mcp"));
        assert_ne!(oauth_file("srv", "https://a.example/mcp"), legacy_oauth_file("srv"));
    }

    #[test]
    fn mcp_oauth_callback_surfaces_error_and_description() {
        let base = "http://127.0.0.1:5555";
        assert_eq!(
            parse_callback("GET /callback?code=abc&state=xyz HTTP/1.1\r\nHost: x\r\n\r\n", base, "/callback"),
            Callback::Url(format!("{base}/callback?code=abc&state=xyz"))
        );
        match parse_callback(
            "GET /callback?error=access_denied&error_description=User%20said%20no&state=s HTTP/1.1\r\n\r\n",
            base,
            "/callback",
        ) {
            Callback::Error(e) => assert!(e.contains("access_denied") && e.contains("User said no"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(parse_callback("GET /favicon.ico HTTP/1.1\r\n\r\n", base, "/callback"), Callback::Other);
        assert_eq!(parse_callback("garbage", base, "/callback"), Callback::Other);
    }

    /// The real listener: a browser redirect carrying `error=` ends the login with that error
    /// (and the page says so) instead of waiting for the timeout.
    #[tokio::test]
    async fn mcp_oauth_callback_listener_reports_error_param() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = tokio::spawn(async move {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            // the request line arrives in two writes: the reader must not stop at the first
            s.write_all(b"GET /callback?error=access_denied&error_descr").await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            s.write_all(b"iption=nope HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            out
        });
        let (mut sock, _) = listener.accept().await.unwrap();
        let head = read_head(&mut sock).await.unwrap();
        let cb = parse_callback(&head, &format!("http://127.0.0.1:{port}"), "/callback");
        let Callback::Error(e) = cb else { panic!("{cb:?}") };
        respond(&mut sock, "400 Bad Request", &format!("mare: login failed — {e}")).await;
        drop(sock);
        let page = client.await.unwrap();
        assert!(page.starts_with("HTTP/1.1 400") && page.contains("access_denied") && page.contains("nope"), "{page}");
    }

    #[tokio::test]
    async fn oauth_begin_enforces_offline_guard_and_allows_loopback_discovery() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("MARE_HOME");
        // Safety: test-only env setup restored before returning, or use isolated check.
        // Note: oauth_file uses state_dir(), which doesn't affect network check in begin().
        let _ = (dir, prev_home);

        // 1. Non-loopback server URL must be rejected before any network I/O.
        let err = match begin("https://example.com/mcp".into(), "srv".into(), OAuthOpts::default()).await {
            Ok(_) => panic!("expected offline guard to reject non-loopback OAuth server URL"),
            Err(e) => e,
        };
        assert!(err.contains("offline test guard"), "expected offline test guard error, got: {err}");

        // 2. Loopback server redirecting OAuth discovery to a non-loopback URL must be rejected
        //    (proves rmcp discovery uses mare_binding::http's redirect/offline guard; rmcp wraps the
        //    redirect-policy error as "OAuth metadata discovery failed for ...").
        let redir_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let redir_port = redir_listener.local_addr().unwrap().port();
        let redir_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let redir_hits_srv = redir_hits.clone();
        let redir_srv = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut s, _)) = redir_listener.accept().await else { break };
                redir_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let resp = "HTTP/1.1 302 Found\r\nLocation: https://example.com/.well-known/oauth-authorization-server\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let redir_err =
            match begin(format!("http://127.0.0.1:{redir_port}/mcp"), "srv".into(), OAuthOpts::default()).await {
                Ok(_) => panic!("expected offline guard to block OAuth discovery redirect to example.com"),
                Err(e) => e,
            };
        redir_srv.abort();
        assert!(
            redir_hits.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "expected discovery request to hit loopback server before redirect block"
        );
        assert!(
            redir_err.contains("offline test guard") || redir_err.contains("OAuth metadata discovery failed"),
            "expected offline guard or wrapped discovery failure on redirect, got: {redir_err}"
        );

        // 3. Positive loopback case: loopback server with metadata + preregistered client succeeds.
        let ok_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let ok_port = ok_listener.local_addr().unwrap().port();
        let meta_body = format!(
            r#"{{"issuer":"http://127.0.0.1:{ok_port}/mcp","authorization_endpoint":"http://127.0.0.1:{ok_port}/authorize","token_endpoint":"http://127.0.0.1:{ok_port}/token","response_types_supported":["code"]}}"#
        );
        let ok_srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = ok_listener.accept().await else { break };
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.contains("/.well-known/oauth-authorization-server") {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{meta_body}",
                        meta_body.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                };
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let opts = OAuthOpts { client_id: Some("test-client".into()), ..Default::default() };
        let login = begin(format!("http://127.0.0.1:{ok_port}/mcp"), "srv".into(), opts).await.unwrap();
        ok_srv.abort();
        assert!(
            login.url.starts_with(&format!("http://127.0.0.1:{ok_port}/authorize")),
            "unexpected auth url: {}",
            login.url
        );
    }

    /// Marker set by [`run_link_local_child`]; the child test refuses to run without it.
    const LINK_LOCAL_CHILD: &str = "MARE_TEST_OAUTH_LINK_LOCAL_CHILD";

    /// Runs `link_local_oauth_endpoints_are_refused_before_any_connection` in a child test process
    /// whose environment is cleared, so the only proxy setting is the local fixture the child sets
    /// as `HTTP_PROXY` (no lower-case twin to remove — Windows names are case-insensitive — and no
    /// `REQUEST_METHOD`, which makes hyper-util ignore proxy variables: hyper-util
    /// client/proxy/matcher.rs:303). Every reqwest client in the child, rmcp's filtered one and
    /// mare's own, therefore routes `http://169.254.169.254/...` to the local fixture should the
    /// address filter ever be lost: the test fails locally and never dials the metadata address.
    fn run_link_local_child() {
        let exe = std::env::current_exe().unwrap();
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["--exact", "mcp::oauth::tests::link_local_oauth_endpoints_are_refused_before_any_connection"])
            .args(["--ignored", "--nocapture", "--test-threads=1"])
            .env_clear()
            .env(LINK_LOCAL_CHILD, "1");
        // what a process needs to start and make temp files on each platform; no proxy variables
        for k in ["PATH", "TMPDIR", "TEMP", "TMP", "SystemRoot", "SYSTEMROOT", "windir", "USERPROFILE", "HOME"] {
            if let Some(v) = std::env::var_os(k) {
                cmd.env(k, v);
            }
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "link-local child failed ({}):\n{stdout}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// SPEC §5.13.1 / lazy#35 #1: the production OAuth path keeps rmcp's address policy, so
    /// link-local metadata endpoints (169.254.169.254 and its IPv4-mapped IPv6 form, cf. Codex
    /// rmcp-client/src/ema_auth_tests.rs:365) are refused with DisallowedAddress before any
    /// connection, for registration and for refresh. Child of [`run_link_local_child`] only.
    #[tokio::test]
    #[ignore = "runs as a child of oauth_production_path_preserves_rmcp_network_and_redirect_protections"]
    async fn link_local_oauth_endpoints_are_refused_before_any_connection() {
        use std::sync::atomic::Ordering;
        assert_eq!(std::env::var(LINK_LOCAL_CHILD).as_deref(), Ok("1"), "only runs in its cleared-environment child");
        let (local_port, local_hits, local_srv) = token_fixture().await;
        // SAFETY: this child process runs this one test, before any client is built.
        unsafe { std::env::set_var("HTTP_PROXY", format!("http://127.0.0.1:{local_port}")) };
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        mare_shared::private::testing::open_to_everyone(dir.path());

        let (store_ll, tok_ll) = seed_store(&dir, "linklocal.json");
        store_ll.save(StoredCredentials::new("test-client".into(), Some(tok_ll), vec![], None)).await.unwrap();
        let mut ll_mgr = auth_manager_with_mode(
            &format!("http://127.0.0.1:{local_port}/mcp"),
            "srv-ll",
            &OAuthOpts::default(),
            AuthManagerMode::ProductionPathNoOfflineGuard,
        )
        .await
        .unwrap();
        let ll_meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
            "issuer": format!("http://127.0.0.1:{local_port}/mcp"),
            "authorization_endpoint": format!("http://127.0.0.1:{local_port}/authorize"),
            "token_endpoint": "http://169.254.169.254/token",
            "registration_endpoint": "http://169.254.169.254/register",
            "response_types_supported": ["code"]
        }))
        .unwrap();
        ll_mgr.set_metadata(ll_meta.clone());
        ll_mgr.configure_client_id("test-client").unwrap();
        ll_mgr.set_credential_store(store_ll);

        let ll_reg_err =
            tokio::time::timeout(Duration::from_secs(10), ll_mgr.register_client("mare", "http://127.0.0.1/cb", &[]))
                .await
                .expect("rmcp MetadataAddressResolver must reject 169.254.169.254 registration immediately")
                .expect_err("link-local 169.254.169.254 registration must be rejected by rmcp");
        let ll_reg_msg = error_chain(&ll_reg_err);
        // rmcp's OAuthHttpError::DisallowedAddress for exactly this URL (rmcp transport/auth.rs:91),
        // not any connection failure
        assert!(
            ll_reg_msg.contains(
                "oauth request to `http://169.254.169.254/register` rejected: address not allowed for this resource"
            ),
            "expected rmcp DisallowedAddress rejection for 169.254.169.254/register, got: {ll_reg_msg}"
        );

        let warn_capture = WarnCapture::default();
        let warn_dispatch = tracing::Dispatch::new(warn_capture.clone());
        let ll_err = {
            use tracing::instrument::WithSubscriber;
            tokio::time::timeout(Duration::from_secs(10), ll_mgr.refresh_token())
                .with_subscriber(warn_dispatch)
                .await
                .expect("rmcp MetadataAddressResolver must reject 169.254.169.254 immediately")
                .expect_err("link-local 169.254.169.254 must be rejected by rmcp")
        };
        let ll_msg = error_chain(&ll_err);
        assert!(
            ll_msg.contains("oauth token refresh failed"),
            "expected rmcp token refresh rejection for 169.254.169.254, got: {ll_msg}"
        );
        let captured_warns = warn_capture.0.lock().unwrap().join("\n").to_ascii_lowercase();
        assert!(
            captured_warns.contains("address not allowed for this resource")
                && captured_warns.contains("169.254.169.254/token"),
            "expected rmcp DisallowedAddress policy warning for 169.254.169.254/token, got: {captured_warns}"
        );
        assert_eq!(
            local_hits.load(Ordering::SeqCst),
            0,
            "filtered 169.254.169.254 must not even reach the local proxy"
        );

        // Negative control: mare's own client (what a production path that dropped rmcp's client
        // would use) takes the same environment proxy, so register and refresh both reach the
        // local fixture and succeed. The filter is what refused them above, and a regression
        // fails here locally instead of dialing 169.254.169.254.
        let unfiltered_http = crate::http::build_client(crate::http::base_builder().unwrap()).unwrap();
        let (store_ll_unfilt, tok_ll_unfilt) = seed_store(&dir, "linklocal-unfilt.json");
        store_ll_unfilt
            .save(StoredCredentials::new("test-client".into(), Some(tok_ll_unfilt), vec![], None))
            .await
            .unwrap();
        let mut ll_unfilt_mgr = auth_manager_with_mode(
            &format!("http://127.0.0.1:{local_port}/mcp"),
            "srv-ll-unfilt",
            &OAuthOpts::default(),
            AuthManagerMode::ProductionPathNoOfflineGuard,
        )
        .await
        .unwrap();
        ll_unfilt_mgr.with_client(unfiltered_http).unwrap();
        ll_unfilt_mgr.set_metadata(ll_meta);
        ll_unfilt_mgr.configure_client_id("test-client").unwrap();
        ll_unfilt_mgr.set_credential_store(store_ll_unfilt);
        ll_unfilt_mgr
            .register_client("mare", "http://127.0.0.1/cb", &[])
            .await
            .expect("removing MetadataAddressResolver filter must allow 169.254.169.254 registration through local proxy fixture");
        let (store_ll_unfilt_tok, tok_ll_unfilt_tok) = seed_store(&dir, "linklocal-unfilt-tok.json");
        store_ll_unfilt_tok
            .save(StoredCredentials::new("bypassed-client".into(), Some(tok_ll_unfilt_tok), vec![], None))
            .await
            .unwrap();
        ll_unfilt_mgr.set_credential_store(store_ll_unfilt_tok);
        ll_unfilt_mgr.refresh_token().await.expect(
            "removing MetadataAddressResolver filter must allow 169.254.169.254 token through local proxy fixture",
        );
        assert_eq!(
            local_hits.load(Ordering::SeqCst),
            2,
            "without the filter both requests reach the local proxy, not 169.254.169.254"
        );

        // IPv4-mapped IPv6 link-local ([::ffff:169.254.169.254], cf. Codex ema_auth_tests.rs:378)
        // must also be rejected by ll_mgr's MetadataAddressResolver without hitting local_srv.
        let v6_ll_meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
            "issuer": format!("http://127.0.0.1:{local_port}/mcp"),
            "authorization_endpoint": format!("http://127.0.0.1:{local_port}/authorize"),
            "token_endpoint": "http://[::ffff:169.254.169.254]/token",
            "registration_endpoint": "http://[::ffff:169.254.169.254]/register",
            "response_types_supported": ["code"]
        }))
        .unwrap();
        ll_mgr.set_metadata(v6_ll_meta);
        let v6_reg_err = ll_mgr
            .register_client("mare", "http://127.0.0.1/cb", &[])
            .await
            .expect_err("IPv4-mapped IPv6 link-local [::ffff:169.254.169.254] registration must be rejected");
        let v6_reg_msg = error_chain(&v6_reg_err);
        assert!(
            v6_reg_msg.contains("address not allowed for this resource"),
            "expected rmcp DisallowedAddress rejection for [::ffff:169.254.169.254], got: {v6_reg_msg}"
        );
        assert_eq!(
            local_hits.load(Ordering::SeqCst),
            2,
            "filtered [::ffff:169.254.169.254] must not hit local fixture"
        );

        local_srv.abort();
    }

    #[tokio::test]
    async fn oauth_production_path_preserves_rmcp_network_and_redirect_protections() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Per-call ProductionPathNoOfflineGuard must NOT disable the process-wide offline guard
        // for concurrent tests.
        assert!(crate::http::offline_guard_active(), "process-wide offline guard must remain active");
        assert!(
            crate::http::check_offline_url("https://example.com").is_err(),
            "concurrent offline guard must continue blocking public URLs"
        );

        // 1a. Prove MetadataAddressResolver actually takes effect: for a non-loopback base URL,
        //     rmcp must reject a real local loopback token_endpoint BEFORE dialing it. If
        //     with_client() were called, MetadataAddressResolver would be replaced and this
        //     listener would be hit and return 200 OK.
        let (local_port, local_hits, local_srv) = token_fixture().await;

        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        mare_shared::private::testing::open_to_everyone(dir.path());

        let (store_nonpub, tok_nonpub) = seed_store(&dir, "nonpub.json");
        store_nonpub.save(StoredCredentials::new("test-client".into(), Some(tok_nonpub), vec![], None)).await.unwrap();
        let mut nonpub_mgr = auth_manager_with_mode(
            "https://example.com/mcp",
            "srv-nonpub",
            &OAuthOpts::default(),
            AuthManagerMode::ProductionPathNoOfflineGuard,
        )
        .await
        .unwrap();
        let nonpub_meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
            "issuer": "https://example.com/mcp",
            "authorization_endpoint": "https://example.com/authorize",
            "token_endpoint": format!("http://127.0.0.1:{local_port}/token"),
            "registration_endpoint": format!("http://127.0.0.1:{local_port}/register"),
            "response_types_supported": ["code"]
        }))
        .unwrap();
        nonpub_mgr.set_metadata(nonpub_meta.clone());
        nonpub_mgr.configure_client_id("test-client").unwrap();
        nonpub_mgr.set_credential_store(store_nonpub);

        let nonpub_reg_err = nonpub_mgr
            .register_client("mare", "http://127.0.0.1/cb", &[])
            .await
            .expect_err("MetadataAddressResolver must reject loopback registration_endpoint for public base_url");
        let nonpub_reg_msg = error_chain(&nonpub_reg_err);
        assert!(
            nonpub_reg_msg.contains("address not allowed for this resource"),
            "expected rmcp DisallowedAddress rejection for loopback registration_endpoint, got: {nonpub_reg_msg}"
        );
        let nonpub_warn_capture = WarnCapture::default();
        let nonpub_warn_dispatch = tracing::Dispatch::new(nonpub_warn_capture.clone());
        let nonpub_err = {
            use tracing::instrument::WithSubscriber;
            nonpub_mgr
                .refresh_token()
                .with_subscriber(nonpub_warn_dispatch)
                .await
                .expect_err("MetadataAddressResolver must reject loopback token_endpoint for public base_url")
        };
        let nonpub_msg = error_chain(&nonpub_err);
        assert!(
            nonpub_msg.contains("oauth token refresh failed"),
            "expected rmcp token refresh rejection, got: {nonpub_msg}"
        );
        let nonpub_warns = nonpub_warn_capture.0.lock().unwrap().join("\n").to_ascii_lowercase();
        assert!(
            nonpub_warns.contains("address not allowed for this resource")
                && nonpub_warns.contains(&format!("127.0.0.1:{local_port}/token")),
            "expected rmcp DisallowedAddress policy warning for loopback token_endpoint, got: {nonpub_warns}"
        );
        assert_eq!(local_hits.load(Ordering::SeqCst), 0, "local listener must never be dialed when resolver rejects");

        // Negative control for 1a: removing MetadataAddressResolver via with_client() hits local_srv and succeeds.
        let unfiltered_http = crate::http::build_client(
            crate::http::base_builder()
                .unwrap()
                .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{local_port}")).unwrap()),
        )
        .unwrap();
        let (store_nonpub_unfilt, tok_nonpub_unfilt) = seed_store(&dir, "nonpub-unfilt.json");
        store_nonpub_unfilt
            .save(StoredCredentials::new("test-client".into(), Some(tok_nonpub_unfilt), vec![], None))
            .await
            .unwrap();
        let mut nonpub_unfilt_mgr = auth_manager_with_mode(
            "https://example.com/mcp",
            "srv-nonpub-unfilt",
            &OAuthOpts::default(),
            AuthManagerMode::ProductionPathNoOfflineGuard,
        )
        .await
        .unwrap();
        nonpub_unfilt_mgr.with_client(unfiltered_http.clone()).unwrap();
        nonpub_unfilt_mgr.set_metadata(nonpub_meta);
        nonpub_unfilt_mgr.configure_client_id("test-client").unwrap();
        nonpub_unfilt_mgr.set_credential_store(store_nonpub_unfilt);
        nonpub_unfilt_mgr.register_client("mare", "http://127.0.0.1/cb", &[]).await.expect(
            "removing MetadataAddressResolver filter must allow registration_endpoint through to local fixture",
        );
        assert_eq!(local_hits.load(Ordering::SeqCst), 1, "unfiltered client must hit local fixture");

        local_srv.abort();

        // 1b. link-local endpoints run in a child process with a cleared environment
        //     (`link_local_oauth_endpoints_are_refused_before_any_connection`).
        run_link_local_child();

        // 2. Token endpoint 307 and 308 redirects must BOTH be refused individually in production
        //    (proves with_client() did not override OAuthHttpRedirectPolicy::Stop).
        for status_line in ["307 Temporary Redirect", "308 Permanent Redirect"] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let token_hits = Arc::new(AtomicUsize::new(0));
            let redirected_hits = Arc::new(AtomicUsize::new(0));
            let token_hits_srv = token_hits.clone();
            let redirected_hits_srv = redirected_hits.clone();
            let status_owned = status_line.to_string();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else { break };
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let resp = if first_line.starts_with("POST /token ") {
                        token_hits_srv.fetch_add(1, Ordering::SeqCst);
                        format!(
                            "HTTP/1.1 {status_owned}\r\nLocation: http://127.0.0.1:{port}/redirected-token\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else if first_line.contains("/redirected-token") {
                        redirected_hits_srv.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"access_token":"leaked","token_type":"Bearer"}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            });

            let (store, token_resp) = seed_store(&dir, &format!("redir-{}.json", &status_line[..3]));
            store.save(StoredCredentials::new("test-client".into(), Some(token_resp), vec![], None)).await.unwrap();

            let mut mgr = auth_manager_with_mode(
                &format!("http://127.0.0.1:{port}/mcp"),
                "srv-redir",
                &OAuthOpts::default(),
                AuthManagerMode::ProductionPathNoOfflineGuard,
            )
            .await
            .unwrap();
            let meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
                "issuer": format!("http://127.0.0.1:{port}/mcp"),
                "authorization_endpoint": format!("http://127.0.0.1:{port}/authorize"),
                "token_endpoint": format!("http://127.0.0.1:{port}/token"),
                "response_types_supported": ["code"]
            }))
            .unwrap();
            mgr.set_metadata(meta);
            mgr.configure_client_id("test-client").unwrap();
            mgr.set_credential_store(store);

            let err = mgr.refresh_token().await.unwrap_err();
            srv.abort();
            assert_eq!(
                token_hits.load(Ordering::SeqCst),
                1,
                "expected /token to be called once for {status_line}: {err}"
            );
            assert_eq!(
                redirected_hits.load(Ordering::SeqCst),
                0,
                "redirected token endpoint must never be hit for {status_line}: {err}"
            );
        }

        // Offline guard must still be active after production-path checks complete.
        assert!(crate::http::offline_guard_active(), "process-wide offline guard must still be active");
    }
}
