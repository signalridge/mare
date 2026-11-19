//! OAuth for streamable-HTTP MCP servers: the file-backed credential store and the loopback
//! browser login. Shape after Codex `codex-rs/rmcp-client` (`oauth.rs`, `perform_oauth_login.rs`,
//! Apache-2.0 — see THIRD_PARTY_NOTICES.md); options after pi `docs/mcp.md` "Authenticate with
//! OAuth" (MIT).
//!
//! Credentials are keyed by server name **and** a hash of its URL (Codex `oauth.rs`
//! `compute_store_key`): when a server's URL changes the old token is never sent to the new
//! address.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, AuthorizationRequest, AuthorizationSession,
    CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use sha2::Digest;
use tokio::sync::{Mutex, OwnedMutexGuard, mpsc};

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

/// `<state_dir>/mcp-oauth/<name>-<sha256(url)[..16]>.json`
pub(crate) fn oauth_file_in(state_dir: &Path, key: &str, url: &str) -> PathBuf {
    let h = sha2::Sha256::digest(url.trim_end_matches('/').as_bytes());
    let hex: String = h.iter().take(8).map(|b| format!("{b:02x}")).collect();
    state_dir.join("mcp-oauth").join(format!("{}-{hex}.json", safe_name(key)))
}

/// `<state>/mcp-oauth/<name>-<sha256(url)[..16]>.json`
pub fn oauth_file(key: &str, url: &str) -> PathBuf {
    oauth_file_in(&mare_shared::paths::state_dir(), key, url)
}

/// Forget the tokens of `key` at `url` under `state_dir`. True when any existed.
pub(crate) fn logout_in(state_dir: &Path, key: &str, url: Option<&str>) -> std::io::Result<bool> {
    let Some(u) = url else {
        return Ok(false);
    };
    match std::fs::remove_file(oauth_file_in(state_dir, key, u)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Forget the tokens of `key` at `url`. True when any existed.
pub(crate) fn logout(key: &str, url: Option<&str>) -> std::io::Result<bool> {
    logout_in(&mare_shared::paths::state_dir(), key, url)
}

const REFRESH_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const REFRESH_LOCK_POLL: Duration = Duration::from_millis(15);

fn oauth_lock_path(cred_path: &Path) -> PathBuf {
    let mut os = cred_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn lock_map_key(cred_path: &Path) -> PathBuf {
    match (cred_path.parent(), cred_path.file_name()) {
        (Some(parent), Some(name)) => dunce::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf()).join(name),
        _ => cred_path.to_path_buf(),
    }
}

fn in_process_refresh_lock(cred_path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<std::sync::Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let key = lock_map_key(cred_path);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

struct FileLockGuard(Option<std::fs::File>);

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        if let Some(file) = self.0.take() {
            let _ = file.unlock();
        }
    }
}

struct RefreshLockGuard {
    // Drop OS file lock before releasing the in-process mutex.
    _file: FileLockGuard,
    _in_process: OwnedMutexGuard<()>,
}

pub struct FileCredentialStore(pub PathBuf);

impl FileCredentialStore {
    /// Save credentials using the production `CredentialStore::save` path.
    pub async fn save_bearer(&self, access_token: &str) -> Result<(), String> {
        let creds = serde_json::from_value::<StoredCredentials>(serde_json::json!({
            "client_id": "test-client",
            "token_response": {
                "access_token": access_token,
                "token_type": "bearer"
            }
        }))
        .map_err(|e| e.to_string())?;
        self.save(creds).await.map_err(|e| e.to_string())
    }

    /// Load credentials using the production `CredentialStore::load` path.
    pub async fn load_present(&self) -> Result<bool, String> {
        self.load().await.map(|c| c.is_some()).map_err(|e| e.to_string())
    }
}

impl FileCredentialStore {
    pub(crate) async fn acquire_refresh_guard_with(
        &self,
        timeout: Duration,
    ) -> Result<CredentialRefreshGuard, AuthError> {
        let lock_path = oauth_lock_path(&self.0);
        let deadline = tokio::time::Instant::now() + timeout;
        let mem_lock = in_process_refresh_lock(&self.0);
        let in_process = tokio::time::timeout_at(deadline, mem_lock.lock_owned()).await.map_err(|_| {
            AuthError::CredentialStoreError(format!(
                "timed out waiting for in-process OAuth refresh lock {}",
                lock_path.display()
            ))
        })?;

        let open_path = lock_path.clone();
        let file = tokio::task::spawn_blocking(move || {
            if let Some(dir) = open_path.parent()
                && !dir.as_os_str().is_empty()
            {
                mare_shared::private::create_dir_all(dir)?;
            }
            mare_shared::private::open(std::fs::OpenOptions::new().create(true).truncate(false).write(true), &open_path)
        })
        .await
        .map_err(|e| AuthError::CredentialStoreError(format!("OAuth refresh lock task failed: {e}")))?
        .map_err(|e| {
            AuthError::CredentialStoreError(format!("cannot open OAuth refresh lock {}: {e}", lock_path.display()))
        })?;

        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(CredentialRefreshGuard::new(RefreshLockGuard {
                        _file: FileLockGuard(Some(file)),
                        _in_process: in_process,
                    }));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    let Some(remaining) =
                        deadline.checked_duration_since(tokio::time::Instant::now()).filter(|d| !d.is_zero())
                    else {
                        return Err(AuthError::CredentialStoreError(format!(
                            "timed out waiting for OAuth refresh lock {} after {}ms",
                            lock_path.display(),
                            timeout.as_millis()
                        )));
                    };
                    tokio::time::sleep(REFRESH_LOCK_POLL.min(remaining)).await;
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(AuthError::CredentialStoreError(format!(
                        "cannot lock OAuth refresh lock {}: {e}",
                        lock_path.display()
                    )));
                }
            }
        }
    }
}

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
    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        self.acquire_refresh_guard_with(REFRESH_LOCK_TIMEOUT).await.map(Some)
    }
}

/// Atomic 0600 write (random-named temp, 0600 from creation → fsync → rename), in a 0700 directory
/// (Windows: private DACLs, `mare_shared::private`)
pub(crate) fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    mare_shared::private::create_dir_all(dir)?;
    mare_shared::paths::write_atomic(path, data, mare_shared::paths::WriteMode::Private)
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
#[path = "oauth_tests.rs"]
mod tests;
