//! OAuth for streamable-HTTP MCP servers: the file-backed credential store and the loopback
//! browser login (Apache-2.0 / MIT).
//!
//! Credentials are keyed by server name **and** a hash of its URL:
//! when a server's URL changes the old token is never sent to the new
//! address.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::Duration;

use futures_util::StreamExt;
use http_body_util::Full;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, AuthorizationMetadataSource, AuthorizationRequest,
    AuthorizationSession, CredentialRefreshGuard, CredentialStore, OAuthHttpClient, OAuthHttpClientError,
    OAuthHttpClientFuture, OAuthHttpRedirectPolicy, OAuthHttpRequest, StoredCredentials,
};
use sha2::Digest;
use tokio::sync::{Mutex, OwnedMutexGuard, mpsc};
use tokio_util::sync::CancellationToken;

/// OAuth options of one server (`oauth = { ... }` in the config).
#[derive(Debug, Clone, Default)]
pub(crate) struct OAuthOpts {
    pub scopes: Vec<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub client_name: Option<String>,
    pub callback_port: Option<u16>,
    pub auth_server_metadata_url: Option<String>,
    /// The server's `tls.ca_bundle`, so discovery and token requests trust the same roots as
    /// the transport.
    pub ca_bundle: Option<String>,
}

impl OAuthOpts {
    pub(crate) fn from_json(v: Option<&serde_json::Value>) -> Self {
        let Some(v) = v.and_then(|v| v.as_object()) else { return Self::default() };
        let s = |key: &str| v.get(key).and_then(|x| x.as_str()).filter(|x| !x.is_empty()).map(str::to_string);
        let scopes = match v.get("scopes") {
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
            Some(serde_json::Value::String(s)) => s.split_whitespace().map(str::to_string).collect(),
            _ => vec![],
        };
        Self {
            scopes,
            client_id: s("client_id"),
            client_secret: s("client_secret"),
            client_name: s("client_name"),
            callback_port: v.get("callback_port").and_then(|x| x.as_u64()).and_then(|p| u16::try_from(p).ok()),
            auth_server_metadata_url: s("auth_server_metadata_url"),
            ca_bundle: v.get("tls").and_then(|t| t.get("ca_bundle")).and_then(|x| x.as_str()).map(str::to_string),
        }
    }
}

fn safe_name(key: &str) -> String {
    key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

/// `<state_dir>/mcp-oauth/<name>-<sha256(url)[..16]>.json`
pub(crate) fn oauth_file_in(state_dir: &Path, key: &str, url: &str) -> PathBuf {
    let h = sha2::Sha256::digest(url.trim_end_matches('/').as_bytes());
    let hex = hex::encode(&h[..8]);
    state_dir.join("mcp-oauth").join(format!("{}-{hex}.json", safe_name(key)))
}

/// `<state>/mcp-oauth/<name>-<sha256(url)[..16]>.json`
pub fn oauth_file(key: &str, url: &str) -> PathBuf {
    oauth_file_in(&mare_shared::paths::state_dir(), key, url)
}

fn remove_oauth_file(path: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Forget the tokens of `key` at `url` under `state_dir`. True when any existed.
#[cfg(test)]
pub(crate) fn logout_in(state_dir: &Path, key: &str, url: Option<&str>) -> std::io::Result<bool> {
    let Some(u) = url else {
        return Ok(false);
    };
    remove_oauth_file(&oauth_file_in(state_dir, key, u))
}

/// Forget the tokens stored at `path` after acquiring the cross-process refresh lock and waiting
/// for any in-flight credential save on that path to finish. True when any existed.
pub(crate) async fn logout_at(path: &Path) -> std::io::Result<bool> {
    let store = FileCredentialStore(path.to_path_buf());
    let refresh_guard = store
        .acquire_refresh_guard_with(REFRESH_LOCK_TIMEOUT)
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let save_lock = in_process_save_lock(path).await;
    let guard = save_lock.lock_owned().await;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        // Drop `_keep_guard` (save lock) before `_keep_refresh` (OS + refresh lock).
        let _keep_refresh = refresh_guard;
        let _keep_guard = guard;
        #[cfg(test)]
        maybe_pause_for_test(&path, "logout");
        remove_oauth_file(&path)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Forget the tokens of `key` at `url` after waiting for any in-flight refresh or credential
/// save on that path to finish. True when any existed.
pub(crate) async fn logout(key: &str, url: Option<&str>) -> std::io::Result<bool> {
    if let Some(u) = url {
        return logout_at(&oauth_file(key, u)).await;
    }
    Ok(false)
}

const REFRESH_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const REFRESH_LOCK_POLL: Duration = Duration::from_millis(15);
const DISCOVERY_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(10);
const CALLBACK_MAX_HEAD_BYTES: usize = 64 * 1024;

struct RefreshLockEntry {
    mutex: Arc<Mutex<()>>,
    active_guard: StdMutex<Weak<RefreshLockGuard>>,
}

fn refresh_lock_map() -> &'static StdMutex<HashMap<PathBuf, Weak<RefreshLockEntry>>> {
    static LOCKS: OnceLock<StdMutex<HashMap<PathBuf, Weak<RefreshLockEntry>>>> = OnceLock::new();
    LOCKS.get_or_init(|| StdMutex::new(HashMap::new()))
}

async fn in_process_refresh_lock(cred_path: &Path) -> Arc<RefreshLockEntry> {
    let key = mare_shared::private::canonicalize_lock_key(cred_path.to_path_buf()).await;
    let map = refresh_lock_map();
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, v| v.strong_count() > 0);
    if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    let entry =
        Arc::new(RefreshLockEntry { mutex: Arc::new(Mutex::new(())), active_guard: StdMutex::new(Weak::new()) });
    guard.insert(key, Arc::downgrade(&entry));
    entry
}

async fn active_refresh_guard(cred_path: &Path) -> Option<Arc<RefreshLockGuard>> {
    let key = mare_shared::private::canonicalize_lock_key(cred_path.to_path_buf()).await;
    let entry = {
        let map = refresh_lock_map().lock().unwrap_or_else(|e| e.into_inner());
        map.get(&key).and_then(Weak::upgrade)
    }?;
    let weak = entry.active_guard.lock().unwrap_or_else(|e| e.into_inner()).clone();
    weak.upgrade()
}

async fn in_process_save_lock(cred_path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<std::sync::Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let key = mare_shared::private::canonicalize_lock_key(cred_path.to_path_buf()).await;
    let map = LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, v| v.strong_count() > 0);
    if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(Mutex::new(()));
    guard.insert(key, Arc::downgrade(&lock));
    lock
}

struct RefreshLockGuard {
    // Drop OS file lock before releasing the in-process mutex and registry entry.
    _file: mare_shared::private::LockGuard,
    _in_process: OwnedMutexGuard<()>,
    _entry: Arc<RefreshLockEntry>,
}

pub struct FileCredentialStore(pub PathBuf);

impl FileCredentialStore {
    /// Save credentials using the production `CredentialStore::save` path.
    #[cfg(any(test, feature = "test-support"))]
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
        let lock_path = mare_shared::paths::sibling_lock_path(&self.0);
        let deadline = tokio::time::Instant::now() + timeout;
        let entry = in_process_refresh_lock(&self.0).await;
        let in_process = tokio::time::timeout_at(deadline, entry.mutex.clone().lock_owned()).await.map_err(|_| {
            AuthError::CredentialStoreError(format!(
                "timed out waiting for in-process OAuth refresh lock {}",
                lock_path.display()
            ))
        })?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let file_guard =
            mare_shared::private::lock_file_async(&lock_path, Some(remaining), REFRESH_LOCK_POLL, true, None)
                .await
                .map_err(|err| match err {
                    mare_shared::private::LockError::TimedOut => AuthError::CredentialStoreError(format!(
                        "timed out waiting for OAuth refresh lock {} after {}ms",
                        lock_path.display(),
                        timeout.as_millis()
                    )),
                    mare_shared::private::LockError::Cancelled => AuthError::CredentialStoreError(format!(
                        "OAuth refresh lock cancelled for {}",
                        lock_path.display()
                    )),
                    mare_shared::private::LockError::Io(e) => AuthError::CredentialStoreError(format!(
                        "cannot lock OAuth refresh lock {}: {e}",
                        lock_path.display()
                    )),
                })?;
        let guard = Arc::new(RefreshLockGuard { _file: file_guard, _in_process: in_process, _entry: entry.clone() });
        *entry.active_guard.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&guard);
        Ok(CredentialRefreshGuard::new(guard))
    }
}

fn token_generation(creds: &StoredCredentials) -> Option<(Option<String>, Option<String>)> {
    let v = serde_json::to_value(creds.token_response.as_ref()?).ok()?;
    let access = v.get("access_token").and_then(|x| x.as_str()).map(str::to_string);
    let refresh = v.get("refresh_token").and_then(|x| x.as_str()).map(str::to_string);
    Some((access, refresh))
}

/// True when `current` on disk is still the same credential generation as `rejected`.
fn same_credential_generation(current: &StoredCredentials, rejected: &StoredCredentials) -> bool {
    let (Some(cur_tok), Some(rej_tok)) = (token_generation(current), token_generation(rejected)) else {
        return false;
    };
    current.client_id == rejected.client_id
        && current.issuer == rejected.issuer
        && current.token_received_at == rejected.token_received_at
        && cur_tok == rej_tok
}

/// Observes refresh rejection and transient throttling signals across one connection's OAuth manager.
#[derive(Default)]
pub(crate) struct RefreshObserver {
    refresh_rejected: AtomicBool,
    retry_after_ms: StdMutex<Option<u64>>,
}

impl RefreshObserver {
    pub(crate) fn record_rejected(&self) {
        self.refresh_rejected.store(true, Ordering::SeqCst);
    }

    pub(crate) fn take_rejected(&self) -> bool {
        self.refresh_rejected.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn record_retry_after_ms(&self, ms: u64) {
        *self.retry_after_ms.lock().unwrap_or_else(|e| e.into_inner()) = Some(ms);
    }

    pub(crate) fn clear_retry_after(&self) {
        *self.retry_after_ms.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn take_retry_after_ms(&self) -> Option<u64> {
        self.retry_after_ms.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

struct ObservedCredentialStore {
    inner: FileCredentialStore,
    observer: Arc<RefreshObserver>,
    last_loaded: StdMutex<Option<StoredCredentials>>,
}

impl ObservedCredentialStore {
    fn new(inner: FileCredentialStore, observer: Arc<RefreshObserver>) -> Self {
        Self { inner, observer, last_loaded: StdMutex::new(None) }
    }
}

#[async_trait::async_trait]
impl CredentialStore for ObservedCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let loaded = self.inner.load().await?;
        *self.last_loaded.lock().unwrap_or_else(|e| e.into_inner()) = loaded.clone();
        Ok(loaded)
    }
    async fn save(&self, c: StoredCredentials) -> Result<(), AuthError> {
        let expected = self.last_loaded.lock().unwrap_or_else(|e| e.into_inner()).clone();
        self.inner.save_if_present_and_matching(&c, expected.as_ref()).await?;
        *self.last_loaded.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
        Ok(())
    }
    async fn clear(&self) -> Result<(), AuthError> {
        self.inner.clear().await?;
        *self.last_loaded.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }
    async fn on_refresh_token_rejected(&self, credentials: &StoredCredentials) -> Result<(), AuthError> {
        self.observer.record_rejected();
        self.inner.on_refresh_token_rejected(credentials).await?;
        let remaining = self.inner.load().await?;
        *self.last_loaded.lock().unwrap_or_else(|e| e.into_inner()) = remaining;
        Ok(())
    }
    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        self.inner.acquire_refresh_guard().await
    }
}

struct LoginSaveGate {
    cancel: CancellationToken,
    in_flight_save: Arc<Mutex<()>>,
}

struct LoginCredentialStore {
    inner: ObservedCredentialStore,
    gate: LoginSaveGate,
}

#[async_trait::async_trait]
impl CredentialStore for LoginCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        self.inner.load().await
    }
    async fn save(&self, c: StoredCredentials) -> Result<(), AuthError> {
        self.inner.inner.save_with_gate(c, Some(&self.gate)).await
    }
    async fn clear(&self) -> Result<(), AuthError> {
        self.inner.clear().await
    }
    async fn on_refresh_token_rejected(&self, credentials: &StoredCredentials) -> Result<(), AuthError> {
        self.inner.on_refresh_token_rejected(credentials).await
    }
    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        self.inner.acquire_refresh_guard().await
    }
}

#[cfg(test)]
struct TestBlockingPause {
    entered_tx: tokio::sync::oneshot::Sender<()>,
    release_rx: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
fn test_blocking_pauses() -> &'static StdMutex<HashMap<(PathBuf, &'static str), TestBlockingPause>> {
    static PAUSES: OnceLock<StdMutex<HashMap<(PathBuf, &'static str), TestBlockingPause>>> = OnceLock::new();
    PAUSES.get_or_init(|| StdMutex::new(HashMap::new()))
}

#[cfg(test)]
fn install_test_blocking_pause(
    path: &Path,
    op: &'static str,
) -> (tokio::sync::oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    test_blocking_pauses()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((path.to_path_buf(), op), TestBlockingPause { entered_tx, release_rx });
    (entered_rx, release_tx)
}

#[cfg(test)]
fn maybe_pause_for_test(path: &Path, op: &'static str) {
    let pause = test_blocking_pauses().lock().unwrap_or_else(|e| e.into_inner()).remove(&(path.to_path_buf(), op));
    if let Some(pause) = pause {
        let _ = pause.entered_tx.send(());
        let _ = pause.release_rx.recv();
    }
}

impl FileCredentialStore {
    /// Persist refreshed credentials only while the credential file still exists on disk and (when
    /// `expected` was observed) still matches the expected generation. Prevents a concurrent
    /// refresh from resurrecting credentials removed by `logout` or overwriting a newer login.
    async fn save_if_present_and_matching(
        &self,
        c: &StoredCredentials,
        expected: Option<&StoredCredentials>,
    ) -> Result<(), AuthError> {
        let active_refresh = active_refresh_guard(&self.0).await;
        let save_lock = in_process_save_lock(&self.0).await;
        let guard = save_lock.lock_owned().await;
        let data = serde_json::to_vec_pretty(c).map_err(|e| AuthError::InternalError(e.to_string()))?;
        let path = self.0.clone();
        let expected = expected.cloned();
        tokio::task::spawn_blocking(move || -> Result<(), AuthError> {
            // Keep any active refresh lock alive until disk I/O completes; drop save lock first.
            let _keep_refresh = active_refresh;
            let _keep_guard = guard;
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(AuthError::AuthorizationRequired);
                }
                Err(e) => return Err(AuthError::InternalError(e.to_string())),
            };
            let current: StoredCredentials = serde_json::from_slice(mare_shared::strip_utf8_bom_bytes(&bytes))
                .map_err(|e| AuthError::InternalError(e.to_string()))?;
            if let Some(exp) = expected.as_ref()
                && !same_credential_generation(&current, exp)
            {
                return Err(AuthError::AuthorizationRequired);
            }
            #[cfg(test)]
            maybe_pause_for_test(&path, "save_matching");
            write_private(&path, &data).map_err(|e| AuthError::InternalError(e.to_string()))
        })
        .await
        .map_err(|e| AuthError::InternalError(e.to_string()))?
    }

    async fn save_with_gate(&self, c: StoredCredentials, gate: Option<&LoginSaveGate>) -> Result<(), AuthError> {
        let active_refresh = active_refresh_guard(&self.0).await;
        let save_lock = match gate {
            Some(gate) => gate.in_flight_save.clone(),
            None => in_process_save_lock(&self.0).await,
        };
        let guard = save_lock.lock_owned().await;
        let cancel = if let Some(gate) = gate {
            if gate.cancel.is_cancelled() {
                return Err(AuthError::CredentialStoreError("OAuth login cancelled".into()));
            }
            Some(gate.cancel.clone())
        } else {
            None
        };
        let data = serde_json::to_vec_pretty(&c).map_err(|e| AuthError::InternalError(e.to_string()))?;
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let _keep_refresh = active_refresh;
            let _keep_guard = guard;
            #[cfg(test)]
            maybe_pause_for_test(&path, "save");
            if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(std::io::Error::other("OAuth login cancelled"));
            }
            write_private(&path, &data)
        })
        .await
        .map_err(|e| AuthError::InternalError(e.to_string()))?
        .map_err(|e| AuthError::InternalError(e.to_string()))
    }
}

#[async_trait::async_trait]
impl CredentialStore for FileCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let save_lock = in_process_save_lock(&self.0).await;
        let guard = save_lock.lock_owned().await;
        let path = self.0.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            let _keep_guard = guard;
            #[cfg(test)]
            maybe_pause_for_test(&path, "load");
            match std::fs::read(&path) {
                Ok(b) => Ok(Some(b)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        })
        .await
        .map_err(|e| AuthError::InternalError(e.to_string()))?
        .map_err(|e| AuthError::InternalError(e.to_string()))?;
        bytes
            .map(|b| serde_json::from_slice(mare_shared::strip_utf8_bom_bytes(&b)))
            .transpose()
            .map_err(|e| AuthError::InternalError(e.to_string()))
    }
    async fn save(&self, c: StoredCredentials) -> Result<(), AuthError> {
        self.save_with_gate(c, None).await
    }
    async fn clear(&self) -> Result<(), AuthError> {
        let active_refresh = active_refresh_guard(&self.0).await;
        let save_lock = in_process_save_lock(&self.0).await;
        let guard = save_lock.lock_owned().await;
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let _keep_refresh = active_refresh;
            let _keep_guard = guard;
            #[cfg(test)]
            maybe_pause_for_test(&path, "clear");
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        })
        .await
        .map_err(|e| AuthError::InternalError(e.to_string()))?
        .map_err(|e| AuthError::InternalError(e.to_string()))
    }
    async fn on_refresh_token_rejected(&self, credentials: &StoredCredentials) -> Result<(), AuthError> {
        // rmcp invokes this while holding `acquire_refresh_guard`; never reacquire the guard here.
        let Some(current) = self.load().await? else {
            return Ok(());
        };
        if !same_credential_generation(&current, credentials) {
            tracing::debug!(
                path = %self.0.display(),
                "preserving newer OAuth credentials after stale refresh rejection"
            );
            return Ok(());
        }
        self.clear().await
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

fn process_env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.trim().is_empty())
}

const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OAUTH_REDIRECTS: usize = 10;
const MAX_OAUTH_RESPONSE_BODY_BYTES: usize = 1024 * 1024;

/// A refused OAuth HTTP operation. The wording matches what rmcp's address policy reports, so
/// callers and logs see the same rejection with or without a custom CA client.
#[derive(Debug)]
enum OAuthHttpPolicyError {
    DisallowedAddress(url::Url),
    TooManyRedirects(usize),
    ResponseBodyTooLarge(usize),
}

impl std::fmt::Display for OAuthHttpPolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DisallowedAddress(url) => {
                write!(f, "OAuth request to `{url}` rejected: address not allowed for this resource")
            }
            Self::TooManyRedirects(n) => write!(f, "OAuth request exceeded {n} redirects"),
            Self::ResponseBodyTooLarge(n) => write!(f, "OAuth HTTP response body exceeds {n} bytes"),
        }
    }
}

impl std::error::Error for OAuthHttpPolicyError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AddressClass {
    Public,
    Loopback,
    Private,
    Blocked,
}

impl AddressClass {
    /// rmcp's metadata address policy (rmcp `transport/auth/metadata_resolver.rs`): loopback and
    /// private addresses are separately allowed by the resource URL, link-local and reserved
    /// addresses never are.
    fn of(ip: IpAddr) -> Self {
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
            v4 => v4,
        };
        match ip {
            IpAddr::V4(v4) if v4.is_loopback() => Self::Loopback,
            IpAddr::V4(v4) if v4.is_private() || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1])) => {
                Self::Private
            }
            IpAddr::V6(v6) if v6.is_loopback() => Self::Loopback,
            IpAddr::V6(v6) if v6.is_unique_local() => Self::Private,
            other if crate::netauth::is_non_public(other) => Self::Blocked,
            _ => Self::Public,
        }
    }
}

fn literal_ip(url: &url::Url) -> Option<IpAddr> {
    match url.host()? {
        url::Host::Ipv4(v4) => Some(IpAddr::V4(v4)),
        url::Host::Ipv6(v6) => Some(IpAddr::V6(v6)),
        url::Host::Domain(_) => None,
    }
}

/// rmcp's `MetadataAddressResolver` policy, kept here because a custom OAuth HTTP client
/// replaces rmcp's own client (which otherwise carries it).
#[derive(Clone)]
struct OAuthAddressPolicy {
    base_ip: Option<IpAddr>,
    base_classes: Vec<AddressClass>,
    unfiltered_hosts: Vec<String>,
}

impl OAuthAddressPolicy {
    fn for_resource(base: &url::Url, allow_private: bool, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let mut base_classes = match base.host() {
            Some(url::Host::Ipv4(v4)) => vec![AddressClass::of(IpAddr::V4(v4))],
            Some(url::Host::Ipv6(v6)) => vec![AddressClass::of(IpAddr::V6(v6))],
            Some(url::Host::Domain(domain)) if crate::http::is_loopback_host(domain) => {
                vec![AddressClass::Loopback]
            }
            _ => vec![],
        };
        if allow_private && !base_classes.contains(&AddressClass::Private) {
            base_classes.push(AddressClass::Private);
        }
        // A proxied request resolves only the proxy's name; its address is not the resource's.
        let unfiltered_hosts = crate::proxyenv::PROXY_VARS
            .iter()
            .filter_map(|var| env(var))
            .filter_map(|proxy| {
                let proxy = if proxy.contains("://") { proxy } else { format!("http://{proxy}") };
                url::Url::parse(&proxy).ok()?.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            })
            .collect();
        Self { base_ip: literal_ip(base), base_classes, unfiltered_hosts }
    }

    fn allows(&self, class: AddressClass) -> bool {
        match class {
            AddressClass::Public => true,
            AddressClass::Loopback | AddressClass::Private => self.base_classes.contains(&class),
            AddressClass::Blocked => false,
        }
    }

    fn allows_url(&self, url: &url::Url) -> bool {
        match literal_ip(url) {
            Some(ip) => self.base_ip == Some(ip) || self.allows(AddressClass::of(ip)),
            None => true,
        }
    }
}

#[derive(Clone)]
struct OAuthDns {
    inner: crate::http::OfflineDnsResolver,
    policy: OAuthAddressPolicy,
}

impl reqwest::dns::Resolve for OAuthDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let this = self.clone();
        Box::pin(async move {
            let host = name.as_str().trim_end_matches('.').to_ascii_lowercase();
            let addrs: Vec<std::net::SocketAddr> = this.inner.resolve(name).await?.collect();
            if this.policy.unfiltered_hosts.contains(&host) {
                return Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs);
            }
            let allowed: Vec<_> =
                addrs.into_iter().filter(|addr| this.policy.allows(AddressClass::of(addr.ip()))).collect();
            if allowed.is_empty() {
                tracing::warn!("rejecting every resolved address of `{host}` for OAuth requests");
                return Err(format!("no address of `{host}` is allowed for OAuth requests from this resource").into());
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

pub(super) fn ca_bundle_certs(ca: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let pem = std::fs::read(ca).map_err(|e| format!("tls.ca_bundle {ca}: {e}"))?;
    let certs = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("tls.ca_bundle {ca}: {e}"))?;
    if certs.is_empty() {
        return Err(format!("tls.ca_bundle {ca}: no certificates found"));
    }
    Ok(certs)
}

/// The OAuth HTTP client: mare's client settings (proxy variables, `MARE_CA_CERTIFICATE`,
/// `SSL_CERT_FILE` / `SSL_CERT_DIR`, the offline test guard) plus the server's `tls.ca_bundle`,
/// while rmcp's metadata address and redirect policies stay in force.
struct OAuthHttpClients {
    follow: reqwest::Client,
    stop: reqwest::Client,
    policy: OAuthAddressPolicy,
    observer: Arc<RefreshObserver>,
}

impl OAuthHttpClients {
    fn build(
        base: &url::Url,
        allow_private: bool,
        ca_bundle: Option<&str>,
        env: &dyn Fn(&str) -> Option<String>,
        observer: Arc<RefreshObserver>,
    ) -> Result<Self, String> {
        let policy = OAuthAddressPolicy::for_resource(base, allow_private, env);
        let hop_policy = policy.clone();
        let follow = oauth_client(
            base,
            allow_private,
            ca_bundle,
            env,
            reqwest::redirect::Policy::custom(move |attempt| {
                if !hop_policy.allows_url(attempt.url()) {
                    let error = OAuthHttpPolicyError::DisallowedAddress(attempt.url().clone());
                    tracing::warn!("{error}");
                    return attempt.error(error);
                }
                if attempt.previous().len() > MAX_OAUTH_REDIRECTS {
                    return attempt.error(OAuthHttpPolicyError::TooManyRedirects(MAX_OAUTH_REDIRECTS));
                }
                crate::http::follow_hop(attempt)
            }),
        )?;
        let stop = oauth_client(base, allow_private, ca_bundle, env, reqwest::redirect::Policy::none())?;
        Ok(Self { follow, stop, policy, observer })
    }

    /// The no-redirect client, installed through `AuthorizationManager::with_client` on the
    /// private-allowing manager (see [`auth_manager_with_env`]).
    fn stop_client(&self) -> reqwest::Client {
        self.stop.clone()
    }
}

/// A mare OAuth client: proxy variables, `MARE_CA_CERTIFICATE` / `SSL_CERT_FILE` / `SSL_CERT_DIR`
/// and the server's `tls.ca_bundle`, the metadata address DNS policy and `redirect`.
fn oauth_client(
    base: &url::Url,
    allow_private: bool,
    ca_bundle: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    redirect: reqwest::redirect::Policy,
) -> Result<reqwest::Client, String> {
    let policy = OAuthAddressPolicy::for_resource(base, allow_private, env);
    let roots = ca_bundle.map(ca_bundle_certs).transpose()?.unwrap_or_default();
    let b = crate::http::base_builder_with_extra_ca(env, roots)?
        .timeout(OAUTH_HTTP_TIMEOUT)
        .dns_resolver(Arc::new(OAuthDns { inner: crate::http::OfflineDnsResolver, policy }))
        .redirect(redirect);
    crate::http::build_client(b)
}

/// `AuthorizationManager::with_client` installs one client for every OAuth operation, but rmcp
/// asks for `Follow` only when registering a client (token exchange and refresh use `Stop`).
/// Follow only when the first request of the chain was the registration endpoint, with the same
/// hop limit and address check as the adapter.
fn registration_redirect_policy(
    policy: OAuthAddressPolicy,
    registration: Option<url::Url>,
) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        let is_registration =
            registration.as_ref().is_some_and(|registration| attempt.previous().first() == Some(registration));
        if !is_registration {
            return attempt.stop();
        }
        if !policy.allows_url(attempt.url()) {
            let error = OAuthHttpPolicyError::DisallowedAddress(attempt.url().clone());
            tracing::warn!("{error}");
            return attempt.error(error);
        }
        if attempt.previous().len() > MAX_OAUTH_REDIRECTS {
            return attempt.error(OAuthHttpPolicyError::TooManyRedirects(MAX_OAUTH_REDIRECTS));
        }
        crate::http::follow_hop(attempt)
    })
}

impl OAuthHttpClient for OAuthHttpClients {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let OAuthHttpRequest { request, redirect_policy, .. } = request;
            let url = url::Url::parse(&request.uri().to_string()).map_err(|e| Box::new(e) as OAuthHttpClientError)?;
            crate::proxyenv::check_url(url.as_str())?;
            if !self.policy.allows_url(&url) {
                let error = OAuthHttpPolicyError::DisallowedAddress(url);
                tracing::warn!("{error}");
                return Err(Box::new(error) as OAuthHttpClientError);
            }
            let client = match redirect_policy {
                OAuthHttpRedirectPolicy::Follow => &self.follow,
                _ => &self.stop,
            };
            let request = reqwest::Request::try_from(request).map_err(|e| Box::new(e) as OAuthHttpClientError)?;
            let response = client.execute(request).await.map_err(|e| Box::new(e) as OAuthHttpClientError)?;
            let status = response.status();
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                let header_pairs: Vec<(String, String)> = response
                    .headers()
                    .iter()
                    .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
                    .collect();
                if let Some(ms) = crate::http::retry_after_ms(&header_pairs) {
                    self.observer.record_retry_after_ms(ms);
                } else {
                    self.observer.clear_retry_after();
                }
            } else if status.is_success() {
                self.observer.clear_retry_after();
            }
            let mut builder = http::Response::builder().status(status).version(response.version());
            for (name, value) in response.headers() {
                builder = builder.header(name, value);
            }
            let mut body = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| Box::new(e) as OAuthHttpClientError)?;
                if chunk.len() > MAX_OAUTH_RESPONSE_BODY_BYTES - body.len() {
                    return Err(Box::new(OAuthHttpPolicyError::ResponseBodyTooLarge(MAX_OAUTH_RESPONSE_BODY_BYTES))
                        as OAuthHttpClientError);
                }
                body.extend_from_slice(&chunk);
            }
            builder.body(body).map_err(|e| Box::new(e) as OAuthHttpClientError)
        })
    }
}

/// The metadata document at a configured `auth_server_metadata_url` (used instead of discovery;
/// HTTPS unless loopback).
async fn fetch_metadata(
    url: &str,
    ca_bundle: Option<&str>,
    enforce_offline: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<AuthorizationMetadata, String> {
    check_endpoint("auth_server_metadata_url", url).and_then(|()| crate::proxyenv::check_url(url))?;
    if enforce_offline {
        crate::http::check_offline_url(url)?;
        crate::http::check_offline_proxy_for_url_with(url, None, env)?;
    }
    let extra_ca = ca_bundle.map(ca_bundle_certs).transpose()?.unwrap_or_default();
    let http = crate::http::build_client(crate::http::base_builder_with_extra_ca(env, extra_ca)?)?;
    let resp = http
        .get(url)
        .send()
        .await
        .map_err(|e| mare_shared::redact::redact_str(&format!("authorization server metadata: {e}")))?;
    if !resp.status().is_success() {
        return Err(format!("authorization server metadata: HTTP {}", resp.status()));
    }
    resp.json::<AuthorizationMetadata>()
        .await
        .map_err(|e| mare_shared::redact::redact_str(&format!("authorization server metadata: {e}")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParamSlot {
    Valid(String),
    Invalid,
}

/// One parsed `Bearer` authentication challenge from a `WWW-Authenticate` header (RFC 9110 §11.2,
/// RFC 6750 §3). Duplicate or malformed parameters within the same challenge are marked invalid.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct BearerChallenge {
    params: HashMap<String, ParamSlot>,
}

impl BearerChallenge {
    fn add_param(&mut self, name: &str, value: Option<String>) {
        let key = name.to_ascii_lowercase();
        let entry = match (self.params.get(&key), value) {
            (None, Some(v)) => ParamSlot::Valid(v),
            _ => ParamSlot::Invalid,
        };
        self.params.insert(key, entry);
    }

    pub(crate) fn param(&self, name: &str) -> Option<&str> {
        match self.params.get(&name.to_ascii_lowercase()) {
            Some(ParamSlot::Valid(v)) => Some(v.as_str()),
            _ => None,
        }
    }

    /// When this Bearer challenge carries `error="insufficient_scope"`, returns `Some(required_scope)`.
    /// Invalid or malformed `scope` values yield `Some(None)`.
    pub(crate) fn insufficient_scope(&self) -> Option<Option<String>> {
        if self.param("error") != Some("insufficient_scope") {
            return None;
        }
        let scope = self.param("scope").filter(|s| valid_bearer_scope(s)).map(str::to_string);
        Some(scope)
    }
}

/// Parse every `Bearer` challenge contained in a single `WWW-Authenticate` header field value.
/// Follows RFC 9110 §11.2 (`challenge = auth-scheme [ 1*SP ( token68 / #auth-param ) ]`) using a
/// segment parser so parameters never leak across
/// challenge boundaries (e.g. `Basic realm="internal", scope="a", Bearer scope="b"`).
pub(crate) fn parse_bearer_challenges(header: &str) -> Vec<BearerChallenge> {
    let Some(segments) = split_unquoted_segments(header) else {
        return Vec::new();
    };
    let mut challenges = Vec::new();
    let mut current: Option<BearerChallenge> = None;

    for segment in segments {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((name, value)) = parse_auth_param(trimmed) {
            if let Some(challenge) = current.as_mut() {
                challenge.add_param(name, value);
            }
            continue;
        }
        if let Some(challenge) = current.take() {
            challenges.push(challenge);
        }
        let Some((scheme, first_param)) = parse_challenge_start(trimmed) else {
            return challenges;
        };
        if scheme.eq_ignore_ascii_case("bearer") {
            let mut challenge = BearerChallenge::default();
            if let Some((name, value)) = first_param {
                challenge.add_param(name, value);
            }
            current = Some(challenge);
        }
    }

    if let Some(challenge) = current {
        challenges.push(challenge);
    }
    challenges
}

/// Find the first `Bearer` challenge in `header` whose `error` is `insufficient_scope`, returning
/// `Some(required_scope)` (`Some(None)` when `scope` is absent or invalid).
pub(crate) fn bearer_insufficient_scope(header: &str) -> Option<Option<String>> {
    parse_bearer_challenges(header).into_iter().find_map(|c| c.insufficient_scope())
}

/// One auth-param of a `Bearer` challenge within a `WWW-Authenticate` value
/// (`error="insufficient_scope"`, `scope=a`), by case-insensitive name; quoted or bare token values.
#[cfg(test)]
pub(crate) fn auth_param(header: &str, name: &str) -> Option<String> {
    parse_bearer_challenges(header).into_iter().find_map(|c| c.param(name).map(str::to_string))
}

type AuthParameter<'a> = (&'a str, Option<String>);
type ChallengeStart<'a> = (&'a str, Option<AuthParameter<'a>>);

fn parse_challenge_start(segment: &str) -> Option<ChallengeStart<'_>> {
    let parameter_start = segment.find(char::is_whitespace);
    let (scheme, parameter) = match parameter_start {
        Some(pos) => (&segment[..pos], parse_auth_param(segment[pos..].trim())),
        None => (segment, None),
    };
    is_http_token(scheme).then_some((scheme, parameter))
}

fn parse_auth_param(segment: &str) -> Option<AuthParameter<'_>> {
    let (name, value) = segment.split_once('=')?;
    let name = name.trim();
    is_http_token(name).then_some((name, parse_auth_param_value(value.trim())))
}

fn parse_auth_param_value(value: &str) -> Option<String> {
    if let Some(quoted) = value.strip_prefix('"') {
        let quoted = quoted.strip_suffix('"')?;
        let mut decoded = String::with_capacity(quoted.len());
        let mut chars = quoted.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                decoded.push(chars.next()?);
            } else {
                decoded.push(c);
            }
        }
        Some(decoded)
    } else {
        is_http_token(value).then(|| value.to_string())
    }
}

fn split_unquoted_segments(header: &str) -> Option<Vec<&str>> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;

    for (pos, ch) in header.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' | ';' if !in_quotes => {
                segments.push(&header[start..pos]);
                start = pos + ch.len_utf8();
            }
            _ => {}
        }
    }

    if in_quotes || escaped {
        None
    } else {
        segments.push(&header[start..]);
        Some(segments)
    }
}

fn valid_bearer_scope(scope: &str) -> bool {
    scope
        .split(' ')
        .all(|token| !token.is_empty() && token.bytes().all(|b| matches!(b, b'!' | b'#'..=b'[' | b']'..=b'~')))
}

fn is_http_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn same_origin(a: &url::Url, b: &url::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

/// An endpoint named by authorization server metadata (or the configured metadata URL) must be
/// `https`, or `http` on a loopback host: authorization codes, tokens and client secrets travel
/// to it, and the MCP authorization specification requires HTTPS for authorization server
/// endpoints.
pub(crate) fn check_endpoint(field: &str, raw: &str) -> Result<(), String> {
    let shown = || mare_shared::redact::redact_str(raw);
    let url = url::Url::parse(raw).map_err(|_| format!("{field} is not a URL: {}", shown()))?;
    let loopback = url.host_str().is_some_and(crate::http::is_loopback_host);
    match url.scheme() {
        "https" if url.host_str().is_some() => Ok(()),
        "http" if loopback => Ok(()),
        _ => Err(format!("{field} must use https (plain http only on loopback): {}", shown())),
    }
}

/// Refuse authorization server metadata mare cannot use safely. PKCE: OAuth 2.1 and the MCP
/// authorization specification require clients to refuse an authorization server that does not
/// advertise `code_challenge_methods_supported` (RFC 8414), and mare only sends `S256`
/// (RFC 7636); rmcp merely warns when the field is absent. Endpoints: see [`check_endpoint`];
/// rmcp checks no scheme here.
pub(crate) fn check_metadata(meta: &AuthorizationMetadata) -> Result<(), String> {
    match &meta.code_challenge_methods_supported {
        Some(methods) if methods.iter().any(|m| m == "S256") => {}
        Some(_) => return Err("the authorization server does not support PKCE S256".into()),
        None => {
            return Err("the authorization server metadata does not advertise PKCE S256 \
                 (code_challenge_methods_supported is missing)"
                .into());
        }
    }
    check_endpoint("authorization_endpoint", &meta.authorization_endpoint)?;
    check_endpoint("token_endpoint", &meta.token_endpoint)?;
    if let Some(r) = &meta.registration_endpoint {
        check_endpoint("registration_endpoint", r)?;
    }
    if let Some(r) = meta.additional_fields.get("revocation_endpoint") {
        check_endpoint("revocation_endpoint", r.as_str().unwrap_or_default())?;
    }
    Ok(())
}

fn validate_challenge_param<'a>(name: &str, value: &'a str) -> Result<&'a str, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c == '"' || c == '\\' || c == '\r' || c == '\n') {
        return Err(format!("invalid `{name}` parameter in OAuth WWW-Authenticate challenge"));
    }
    Ok(trimmed)
}

fn format_normalized_challenge(resource_metadata: Option<&str>, scope: Option<&str>) -> Result<Option<String>, String> {
    let mut parts = Vec::with_capacity(2);
    if let Some(url) = resource_metadata {
        let safe_url = validate_challenge_param("resource_metadata", url)?;
        parts.push(format!("resource_metadata=\"{safe_url}\""));
    }
    if let Some(sc) = scope {
        let safe_scope = validate_challenge_param("scope", sc)?;
        parts.push(format!("scope=\"{safe_scope}\""));
    }
    if parts.is_empty() { Ok(None) } else { Ok(Some(format!("Bearer {}", parts.join(", ")))) }
}

/// `rmcp` parses `WWW-Authenticate` via case-insensitive substring search for
/// `resource_metadata=` (both on the challenge passed to `resolve_metadata_from_challenge`
/// and when it re-probes the resource endpoint on fallback). Reject any header where such a
/// substring carries a cross-origin pointer before handing control to `rmcp`.
fn reject_rmcp_cross_origin_pointers(header: &str, base: &url::Url) -> Result<(), String> {
    let lower = header.to_ascii_lowercase();
    let needle = "resource_metadata=";
    let mut offset = 0;
    while let Some(pos) = lower[offset..].find(needle) {
        let val_start = offset + pos + needle.len();
        let rest = header[val_start..].trim_start();
        let leading_ws = header[val_start..].len() - rest.len();
        let (raw_val, consumed) = if let Some(q) = rest.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = q.char_indices();
            let mut end = q.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, n)) = chars.next() {
                            out.push(n);
                        }
                    }
                    '"' => {
                        end = i + 1;
                        break;
                    }
                    c => out.push(c),
                }
            }
            (out, 1 + end.min(q.len()))
        } else {
            let end = rest.find(|c: char| c == ',' || c.is_whitespace()).unwrap_or(rest.len());
            (rest[..end].to_string(), end)
        };
        let trimmed = raw_val.trim();
        if !trimmed.is_empty() {
            let target = url::Url::parse(trimmed).or_else(|_| base.join(trimmed));
            if !target.is_ok_and(|t| same_origin(base, &t)) {
                return Err(format!(
                    "the MCP server's protected resource metadata is on another origin ({}); \
                     mare only follows metadata on the server's own origin",
                    mare_shared::redact::redact_str(trimmed)
                ));
            }
        }
        offset = val_start + leading_ws + consumed.max(1);
        if offset >= header.len() {
            break;
        }
    }
    Ok(())
}

/// Ask the server for its `WWW-Authenticate` challenge (a plain GET, no redirects, as rmcp's own
/// probe). A challenge whose `resource_metadata` points at another origin is refused: RFC 9728
/// lets the metadata live elsewhere, but rmcp then follows it to any public host, so a response
/// from the server would steer discovery (and the user's browser) to a host the server's
/// origin never vouched for. Returns a normalized Bearer challenge carrying only the validated
/// same-origin `resource_metadata` and/or `scope` parameters so downstream parsing cannot be
/// confused by lookalike parameters such as `x_resource_metadata=...`.
async fn probe_challenge(
    server_url: &str,
    ca_bundle: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, String> {
    let base = url::Url::parse(server_url).map_err(|e| format!("invalid MCP server URL: {e}"))?;
    crate::proxyenv::check_url(server_url)?;
    let extra_ca = ca_bundle.map(ca_bundle_certs).transpose()?.unwrap_or_default();
    let b = crate::http::base_builder_with_extra_ca(env, extra_ca)?
        .redirect(reqwest::redirect::Policy::none())
        .timeout(DISCOVERY_PROBE_TIMEOUT);
    let resp = crate::http::build_client(b)?
        .get(base.clone())
        .header("MCP-Protocol-Version", "2024-11-05")
        .send()
        .await
        .map_err(|e| mare_shared::redact::redact_str(&format!("OAuth discovery: {e}")))?;
    if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
        return Ok(None);
    }
    let mut same_origin_challenge: Option<String> = None;
    let mut scope_only_challenge: Option<String> = None;
    for value in resp.headers().get_all(reqwest::header::WWW_AUTHENTICATE) {
        let Ok(value) = value.to_str() else { continue };
        reject_rmcp_cross_origin_pointers(value, &base)?;
        for challenge in parse_bearer_challenges(value) {
            let scope = challenge.param("scope").filter(|s| !s.trim().is_empty());
            if let Some(pointer) = challenge.param("resource_metadata").filter(|p| !p.trim().is_empty()) {
                let target = url::Url::parse(pointer.trim()).or_else(|_| base.join(pointer.trim()));
                match target {
                    Ok(t) if same_origin(&base, &t) => {
                        if same_origin_challenge.is_none() {
                            same_origin_challenge = format_normalized_challenge(Some(t.as_str()), scope)?;
                        }
                    }
                    _ => {
                        return Err(format!(
                            "the MCP server's protected resource metadata is on another origin ({}); \
                             mare only follows metadata on the server's own origin",
                            mare_shared::redact::redact_str(pointer)
                        ));
                    }
                }
            } else if scope_only_challenge.is_none()
                && let Some(sc) = scope
            {
                scope_only_challenge = format_normalized_challenge(None, Some(sc))?;
            }
        }
    }
    Ok(same_origin_challenge.or(scope_only_challenge))
}

async fn resolve_and_check_metadata(
    m: &AuthorizationManager,
    server_url: &str,
    opts: &OAuthOpts,
    env: &dyn Fn(&str) -> Option<String>,
    register: bool,
) -> Result<AuthorizationMetadata, String> {
    let meta = if let Some(meta_url) = &opts.auth_server_metadata_url {
        fetch_metadata(meta_url, opts.ca_bundle.as_deref(), crate::http::offline_guard_active(), env).await?
    } else {
        let challenge = probe_challenge(server_url, opts.ca_bundle.as_deref(), env).await?;
        let res = m
            .resolve_metadata_from_challenge(challenge.as_deref())
            .await
            .map_err(|e| mare_shared::redact::redact_str(&e.to_string()))?;
        if res.source == AuthorizationMetadataSource::LegacyEndpointFallback {
            return Err("the MCP server publishes no OAuth metadata (no protected resource or authorization \
                 server metadata); set oauth.auth_server_metadata_url"
                .into());
        }
        res.metadata
    };
    check_metadata(&meta)?;
    check_metadata_addresses(server_url, &meta, env, register)?;
    Ok(meta)
}

/// Extract the canonical RFC 8707 `resource` indicator resolved during discovery (local, zero
/// network I/O) so a loopback runtime manager backed by [`OAuthHttpClients`] preserves the exact
/// `resource` parameter discovered via PRM.
async fn discovered_resource_url(disc: &mut AuthorizationManager, meta: &AuthorizationMetadata) -> Option<String> {
    disc.set_metadata(meta.clone());
    disc.configure_client_id("__mare_resource_probe").ok()?;
    let auth_url = disc.get_authorization_url(&[]).await.ok()?;
    let parsed = url::Url::parse(&auth_url).ok()?;
    parsed.query_pairs().find(|(k, _)| k == "resource").map(|(_, v)| v.into_owned())
}

/// Resolve and check the authorization server metadata of `server_url`: the configured
/// `auth_server_metadata_url`, otherwise discovery (RFC 9728 protected resource metadata, then
/// RFC 8414 / OIDC at the server's origin). Endpoints rmcp synthesizes when the server publishes
/// nothing are refused: current MCP revisions require metadata discovery.
pub(crate) async fn discover(
    m: &mut AuthorizationManager,
    server_url: &str,
    opts: &OAuthOpts,
    env: &dyn Fn(&str) -> Option<String>,
    register: bool,
) -> Result<(), String> {
    let meta = resolve_and_check_metadata(m, server_url, opts, env, register).await?;
    if is_loopback(server_url) {
        // The private-allowing manager's `with_client` client carries no per-request redirect
        // policy. Restore rmcp's split here: registration follows its redirects (address and hop
        // checked); token exchange and refresh stop. Set before the session starts so dynamic
        // registration in `begin` follows.
        let base = url::Url::parse(server_url).map_err(|e| format!("invalid MCP server URL: {e}"))?;
        let policy = OAuthAddressPolicy::for_resource(&base, true, env);
        let registration = meta.registration_endpoint.as_deref().and_then(|endpoint| url::Url::parse(endpoint).ok());
        let client = oauth_client(
            &base,
            true,
            opts.ca_bundle.as_deref(),
            env,
            registration_redirect_policy(policy, registration),
        )?;
        m.with_client(client).map_err(|e| mare_shared::redact::redact_str(&e.to_string()))?;
    }
    m.set_metadata(meta);
    Ok(())
}

/// The endpoints mare itself calls must also pass the metadata address policy and proxy check: a
/// loopback resource's `new_allowing_private_addresses` manager takes a `with_client` client with
/// no filter that skips the adapter, so a private authorization server could name a link-local
/// token or registration endpoint (the browser opens the authorization one). rmcp's metadata
/// fetches through it are unchecked: a SOCKS/PAC proxy there fails with reqwest's error, not mare's.
fn check_metadata_addresses(
    server_url: &str,
    meta: &AuthorizationMetadata,
    env: &dyn Fn(&str) -> Option<String>,
    register: bool,
) -> Result<(), String> {
    // The adapter checks every non-loopback request itself; only loopback resources need this.
    if !is_loopback(server_url) {
        return Ok(());
    }
    let base = url::Url::parse(server_url).map_err(|e| format!("invalid MCP server URL: {e}"))?;
    let policy = OAuthAddressPolicy::for_resource(&base, true, env);
    let mut endpoints = vec![("token_endpoint", Some(meta.token_endpoint.as_str()))];
    // Dynamic registration is the only time the registration endpoint is requested; a
    // pre-registered client must not be refused because of an endpoint this flow never uses.
    if register {
        endpoints.push(("registration_endpoint", meta.registration_endpoint.as_deref()));
    }
    for (field, endpoint) in endpoints {
        let Some(endpoint) = endpoint else { continue };
        let url = url::Url::parse(endpoint).map_err(|e| format!("{field} is not a URL: {e}"))?;
        if !policy.allows_url(&url) {
            return Err(format!(
                "{field} address is not allowed for this resource: {}",
                mare_shared::redact::redact_str(endpoint)
            ));
        }
        crate::proxyenv::check_url(url.as_str()).map_err(|e| format!("{field}: {e}"))?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthManagerMode {
    Default,
    #[cfg(test)]
    ProductionPathNoOfflineGuard,
}

#[cfg(test)]
pub(crate) async fn auth_manager_with_mode(
    url: &str,
    key: &str,
    mode: AuthManagerMode,
) -> Result<AuthorizationManager, String> {
    auth_manager_with_env(url, key, mode, None, &process_env).await
}

#[cfg(test)]
async fn auth_manager_with_env(
    url: &str,
    key: &str,
    mode: AuthManagerMode,
    ca_bundle: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<AuthorizationManager, String> {
    auth_manager_with_env_and_observer(url, key, mode, ca_bundle, env, Arc::new(RefreshObserver::default())).await
}

#[cfg(test)]
async fn auth_manager_with_env_and_observer(
    url: &str,
    key: &str,
    mode: AuthManagerMode,
    ca_bundle: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    observer: Arc<RefreshObserver>,
) -> Result<AuthorizationManager, String> {
    auth_manager_with_env_and_observer_and_gate(url, key, mode, ca_bundle, env, observer, None).await
}

async fn auth_manager_with_env_and_observer_and_gate(
    url: &str,
    key: &str,
    mode: AuthManagerMode,
    ca_bundle: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    observer: Arc<RefreshObserver>,
    save_gate: Option<LoginSaveGate>,
) -> Result<AuthorizationManager, String> {
    let enforce_offline = match mode {
        AuthManagerMode::Default => crate::http::offline_guard_active(),
        #[cfg(test)]
        AuthManagerMode::ProductionPathNoOfflineGuard => false,
    };
    if enforce_offline {
        crate::http::check_offline_url(url)?;
        crate::http::check_offline_proxy_for_url_with(url, None, env)?;
    }
    let base = url::Url::parse(url).map_err(|e| format!("invalid MCP server URL: {e}"))?;
    // a local development server is on a private address by definition, so its endpoints may be
    // private; otherwise only public endpoints are allowed
    let allow_private = is_loopback(url);
    // mare's own client carries the CA roots (MARE_CA_CERTIFICATE / SSL_CERT_FILE / SSL_CERT_DIR
    // and the server's tls.ca_bundle).
    let http = OAuthHttpClients::build(&base, allow_private, ca_bundle, env, observer.clone())?;
    let mut m = if allow_private {
        // rmcp's `allow_private_metadata_addresses` (and with it the declared candidate order,
        // including a private IP authorization server) is only set by
        // `new_allowing_private_addresses`, whose own client cannot carry mare's CA roots.
        // Install mare's client there instead: all requests keep the CA, the proxy and DNS
        // policy and no redirects. `with_client` drops rmcp's per-request address filter, which
        // `check_metadata_addresses` restores for every client-called endpoint before use.
        let mut m = AuthorizationManager::new_allowing_private_addresses(url).await.map_err(|e| e.to_string())?;
        m.with_client(http.stop_client()).map_err(|e| e.to_string())?;
        m
    } else {
        AuthorizationManager::new_with_oauth_http_client(url, Arc::new(http)).await.map_err(|e| e.to_string())?
    };
    let observed = ObservedCredentialStore::new(FileCredentialStore(oauth_file(key, url)), observer);
    if let Some(gate) = save_gate {
        m.set_credential_store(LoginCredentialStore { inner: observed, gate });
    } else {
        m.set_credential_store(observed);
    }
    Ok(m)
}

/// The OAuth manager for one server, with its `tls.ca_bundle` applied to discovery, registration
/// and token requests as well as the transport.
#[cfg(test)]
pub(crate) async fn auth_manager_with_ca(
    url: &str,
    key: &str,
    ca_bundle: Option<&str>,
) -> Result<AuthorizationManager, String> {
    auth_manager_with_env(url, key, AuthManagerMode::Default, ca_bundle, &process_env).await
}

async fn auth_manager_for_login(
    url: &str,
    key: &str,
    ca_bundle: Option<&str>,
    save_gate: LoginSaveGate,
) -> Result<AuthorizationManager, String> {
    auth_manager_with_env_and_observer_and_gate(
        url,
        key,
        AuthManagerMode::Default,
        ca_bundle,
        &process_env,
        Arc::new(RefreshObserver::default()),
        Some(save_gate),
    )
    .await
}

/// Resolve metadata and build the runtime `AuthorizationManager` + [`RefreshObserver`] for
/// connecting to an OAuth MCP server. Both loopback and non-loopback connections route runtime
/// token refreshes through [`OAuthHttpClients`] so `Retry-After` headers, CA roots, proxy/DNS
/// address policy, and redirect rules apply identically.
pub(crate) async fn connect_auth_manager(
    server_url: &str,
    key: &str,
    opts: &OAuthOpts,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(AuthorizationManager, Arc<RefreshObserver>), String> {
    if crate::http::offline_guard_active() {
        crate::http::check_offline_url(server_url)?;
        crate::http::check_offline_proxy_for_url_with(server_url, None, env)?;
    }
    let base = url::Url::parse(server_url).map_err(|e| format!("invalid MCP server URL: {e}"))?;
    let allow_private = is_loopback(server_url);
    let observer = Arc::new(RefreshObserver::default());
    let http =
        Arc::new(OAuthHttpClients::build(&base, allow_private, opts.ca_bundle.as_deref(), env, observer.clone())?);
    let (mut manager, meta) = if allow_private {
        // Loopback discovery still runs through `new_allowing_private_addresses` so rmcp preserves
        // declared candidate order (including private-IP authorization servers). Afterwards we
        // transfer the validated metadata and canonical PRM `resource` to an adapter-backed
        // manager so runtime refreshes flow through `OAuthHttpClients` (capturing `Retry-After`
        // and applying the same SSRF/address/TLS/redirect policy).
        let mut disc =
            AuthorizationManager::new_allowing_private_addresses(server_url).await.map_err(|e| e.to_string())?;
        disc.with_client(http.stop_client()).map_err(|e| e.to_string())?;
        let meta = resolve_and_check_metadata(&disc, server_url, opts, env, false).await?;
        let effective_resource =
            discovered_resource_url(&mut disc, &meta).await.unwrap_or_else(|| server_url.to_string());
        let manager = AuthorizationManager::new_with_oauth_http_client(&effective_resource, http)
            .await
            .map_err(|e| e.to_string())?;
        (manager, meta)
    } else {
        let manager =
            AuthorizationManager::new_with_oauth_http_client(server_url, http).await.map_err(|e| e.to_string())?;
        let meta = resolve_and_check_metadata(&manager, server_url, opts, env, false).await?;
        (manager, meta)
    };
    manager.set_metadata(meta);
    manager.set_credential_store(ObservedCredentialStore::new(
        FileCredentialStore(oauth_file(key, server_url)),
        observer.clone(),
    ));
    Ok((manager, observer))
}

#[cfg(test)]
pub(crate) async fn auth_manager(url: &str, key: &str) -> Result<AuthorizationManager, String> {
    auth_manager_with_mode(url, key, AuthManagerMode::Default).await
}

// ---- the loopback callback --------------------------------------------------------------

/// What the browser sent to the redirect URI: the full URL, or the server's `error=`.
#[derive(Debug, PartialEq)]
pub(crate) enum Callback {
    Url(String),
    Error { message: String, state: Option<String> },
    Other,
}

fn query_param(query: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

fn url_state_param(raw_url: &str) -> Option<String> {
    url::Url::parse(raw_url).ok().and_then(|u| u.query().and_then(|q| query_param(q, "state")))
}

/// Classify a callback path + optional query (from Hyper's `Request::uri()` or a pasted URL).
/// `base` is the redirect URI's origin (`http://127.0.0.1:port`).
pub(crate) fn classify_callback_parts(path: &str, query: Option<&str>, base: &str, path_prefix: &str) -> Callback {
    if path != path_prefix {
        return Callback::Other;
    }
    let query = query.unwrap_or("");
    if let Some(err) = query_param(query, "error") {
        let desc = query_param(query, "error_description").map(|d| format!(": {d}")).unwrap_or_default();
        return Callback::Error {
            message: format!("the authorization server refused the login ({err}{desc})"),
            state: query_param(query, "state"),
        };
    }
    if query.is_empty() {
        Callback::Url(format!("{base}{path}"))
    } else {
        Callback::Url(format!("{base}{path}?{query}"))
    }
}

fn callback_text_response(status: http::StatusCode, body: String) -> http::Response<Full<bytes::Bytes>> {
    http::Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(http::header::CONNECTION, "close")
        .body(Full::new(bytes::Bytes::from(body)))
        .expect("valid plain-text callback response")
}

/// Serve one loopback HTTP/1 OAuth callback connection via Hyper with bounded header read timeout
/// and request head size.
async fn serve_callback_connection<T, F, Fut>(
    sock: tokio::net::TcpStream,
    base: &str,
    path_prefix: &str,
    read_timeout: Duration,
    on_callback: F,
) -> Option<T>
where
    F: Fn(Callback) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = (http::StatusCode, String, Option<T>)> + Send + 'static,
    T: Send + 'static,
{
    let base = base.to_string();
    let path_prefix = path_prefix.to_string();
    let on_callback = Arc::new(on_callback);
    let outcome: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
    let outcome_svc = outcome.clone();
    let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
        let base = base.clone();
        let path_prefix = path_prefix.clone();
        let on_callback = on_callback.clone();
        let outcome_svc = outcome_svc.clone();
        async move {
            let cb = classify_callback_parts(req.uri().path(), req.uri().query(), &base, &path_prefix);
            let (status, body, res) = on_callback(cb).await;
            if let Some(val) = res {
                *outcome_svc.lock().await = Some(val);
            }
            Ok::<_, std::convert::Infallible>(callback_text_response(status, body))
        }
    });
    let mut builder = http1::Builder::new();
    builder
        .keep_alive(false)
        .timer(TokioTimer::new())
        .header_read_timeout(read_timeout)
        .max_buf_size(CALLBACK_MAX_HEAD_BYTES)
        .max_header_size(CALLBACK_MAX_HEAD_BYTES);
    let _ = builder.serve_connection(TokioIo::new(sock), svc).await;
    outcome.lock().await.take()
}

/// A started login: the session and the callback listeners (127.0.0.1 and ::1).
type Pending = (AuthorizationSession, Vec<tokio::net::TcpListener>);

pub struct OAuthLogin {
    pub(crate) url: String,
    pub(crate) redirect: String,
    cred_path: PathBuf,
    state: Arc<StdMutex<Option<Pending>>>,
    cancel: CancellationToken,
    in_flight_save: Arc<Mutex<()>>,
    paste_tx: mpsc::UnboundedSender<String>,
    paste_rx: Arc<Mutex<mpsc::UnboundedReceiver<String>>>,
}

/// Start a login: listen on 127.0.0.1 and ::1 (same port; `callback_port` when configured),
/// discover (or take the configured) authorization server metadata, and build the URL to open.
#[cfg(test)]
pub(crate) async fn begin(server_url: String, key: String, opts: OAuthOpts) -> Result<OAuthLogin, String> {
    begin_with_cancel(server_url, key, opts, None).await
}

/// Start a login, cancelling discovery and releasing bound listeners immediately if `cancel` fires.
pub(crate) async fn begin_with_cancel(
    server_url: String,
    key: String,
    opts: OAuthOpts,
    cancel: Option<CancellationToken>,
) -> Result<OAuthLogin, String> {
    let cancel = cancel.unwrap_or_default();
    if cancel.is_cancelled() {
        return Err("OAuth login cancelled".into());
    }
    crate::http::check_offline_url(&server_url)?;
    let port = opts.callback_port.unwrap_or(0);
    let v4 = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| {
        mare_shared::redact::redact_str(&format!("cannot listen on 127.0.0.1:{port} for the OAuth callback: {e}"))
    })?;
    let port = v4.local_addr().map_err(|e| e.to_string())?.port();
    let mut listeners = vec![v4];
    if let Ok(v6) = tokio::net::TcpListener::bind(("::1", port)).await {
        listeners.push(v6);
    }
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let cred_path = oauth_file(&key, &server_url);
    let in_flight_save = in_process_save_lock(&cred_path).await;
    let session = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("OAuth login cancelled".into()),
        res = async {
            let mut manager = auth_manager_for_login(
                &server_url,
                &key,
                opts.ca_bundle.as_deref(),
                LoginSaveGate { cancel: cancel.clone(), in_flight_save: in_flight_save.clone() },
            )
            .await?;
            discover(&mut manager, &server_url, &opts, &process_env, opts.client_id.is_none()).await?;
            let mut req = AuthorizationRequest::new(redirect.clone())
                .with_client_name(opts.client_name.clone().unwrap_or_else(|| "mare".into()))
                .with_initial_scope_selection();
            if !opts.scopes.is_empty() {
                req = req.with_scopes(opts.scopes.clone());
            }
            if let Some(id) = &opts.client_id {
                req = req.with_preregistered_client(id.clone());
            }
            if let Some(s) = &opts.client_secret {
                req = req.with_client_secret(s.clone());
            }
            AuthorizationSession::new(manager, req)
                .await
                .map_err(|(_, e)| mare_shared::redact::redact_str(&e.to_string()))
        } => res?,
    };
    let url = session.get_authorization_url().to_string();
    let (paste_tx, paste_rx) = mpsc::unbounded_channel();
    Ok(OAuthLogin {
        url,
        redirect,
        cred_path,
        state: Arc::new(StdMutex::new(Some((session, listeners)))),
        cancel,
        in_flight_save,
        paste_tx,
        paste_rx: Arc::new(Mutex::new(paste_rx)),
    })
}

impl OAuthLogin {
    /// Abort an in-progress login wait and immediately release any bound callback listeners.
    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
        self.state.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Wait for any in-flight `spawn_blocking` credential write started by this login to finish.
    pub(crate) async fn wait_save_idle(&self) {
        let _ = self.in_flight_save.lock().await;
    }

    /// The redirected URL pasted by the user (browser on another machine, e.g. over SSH).
    pub(crate) fn paste(&self, url: String) {
        let _ = self.paste_tx.send(url);
    }

    /// Wait for the browser's redirect (either listener) or a pasted URL; exchange the code and
    /// store the tokens.
    pub(crate) async fn finish(&self, timeout: Duration) -> Result<(), String> {
        if self.cancel.is_cancelled() {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).take();
            return Err("OAuth login cancelled".into());
        }
        let Some((session, listeners)) = self.state.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return Err("this login was already finished".into());
        };
        let store = Arc::new(FileCredentialStore(self.cred_path.clone()));
        let session = Arc::new(Mutex::new(Some(session)));
        let base = self.redirect.trim_end_matches("/callback").to_string();
        let expected_state = Arc::new(url_state_param(&self.url));
        let mut paste = self.paste_rx.lock().await;
        let cancel = self.cancel.clone();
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
                        let pasted = pasted.trim();
                        let parsed = url::Url::parse(pasted).map_err(|e| format!("not a URL: {e}"))?;
                        match classify_callback_parts(parsed.path(), parsed.query(), &base, "/callback") {
                            Callback::Url(u) => {
                                let _guard = store
                                    .acquire_refresh_guard_with(REFRESH_LOCK_TIMEOUT)
                                    .await
                                    .map_err(|e| mare_shared::redact::redact_str(&e.to_string()))?;
                                if cancel.is_cancelled() {
                                    return Err("OAuth login cancelled".into());
                                }
                                let Some(session) = session.lock().await.take() else {
                                    return Err("this login was already finished".into());
                                };
                                return session
                                    .handle_callback_url(&u)
                                    .await
                                    .map(|_| ())
                                    .map_err(|e| mare_shared::redact::redact_str(&e.to_string()));
                            }
                            Callback::Error { message, state } => {
                                if expected_state.as_deref().is_some_and(|exp| state.as_deref() != Some(exp)) {
                                    return Err("OAuth callback state mismatch".into());
                                }
                                return Err(mare_shared::redact::redact_str(&message));
                            }
                            Callback::Other => return Err("the pasted URL isn't the /callback redirect".into()),
                        }
                    }
                    acc = accept => {
                        let (sock, _) = acc.map_err(|e| e.to_string())?;
                        let store = store.clone();
                        let session = session.clone();
                        let expected_state = expected_state.clone();
                        let outcome = serve_callback_connection(
                            sock,
                            &base,
                            "/callback",
                            CALLBACK_READ_TIMEOUT,
                            move |cb| {
                                let store = store.clone();
                                let session = session.clone();
                                let expected_state = expected_state.clone();
                                async move {
                                    let state_matches = |got: Option<&str>| match expected_state.as_deref() {
                                        Some(exp) => got == Some(exp),
                                        None => true,
                                    };
                                    match cb {
                                        Callback::Other => (http::StatusCode::NOT_FOUND, String::new(), None),
                                        Callback::Error { message, state } => {
                                            // Validate OAuth `state` before terminating the listener so unrelated
                                            // local requests to `/callback?error=...` cannot abort an active login.
                                            if !state_matches(state.as_deref()) {
                                                return (
                                                    http::StatusCode::BAD_REQUEST,
                                                    "mare: invalid OAuth state".to_string(),
                                                    None,
                                                );
                                            }
                                            let e = mare_shared::redact::redact_str(&message);
                                            (
                                                http::StatusCode::BAD_REQUEST,
                                                format!("mare: login failed — {e}"),
                                                Some(Err(e)),
                                            )
                                        }
                                        Callback::Url(u) => {
                                            if !state_matches(url_state_param(&u).as_deref()) {
                                                return (
                                                    http::StatusCode::BAD_REQUEST,
                                                    "mare: invalid OAuth state".to_string(),
                                                    None,
                                                );
                                            }
                                            let _guard = match store.acquire_refresh_guard_with(REFRESH_LOCK_TIMEOUT).await {
                                                Ok(g) => g,
                                                Err(e) => {
                                                    let e = mare_shared::redact::redact_str(&e.to_string());
                                                    return (
                                                        http::StatusCode::BAD_REQUEST,
                                                        format!("mare: login failed — {e}"),
                                                        Some(Err(e)),
                                                    );
                                                }
                                            };
                                            let Some(session) = session.lock().await.take() else {
                                                let e = "this login was already finished".to_string();
                                                return (
                                                    http::StatusCode::BAD_REQUEST,
                                                    format!("mare: login failed — {e}"),
                                                    Some(Err(e)),
                                                );
                                            };
                                            let res = session
                                                .handle_callback_url(&u)
                                                .await
                                                .map(|_| ())
                                                .map_err(|e| mare_shared::redact::redact_str(&e.to_string()));
                                            let (status, body) = match &res {
                                                Ok(()) => (
                                                    http::StatusCode::OK,
                                                    "mare: logged in — you can close this window".to_string(),
                                                ),
                                                Err(e) => (
                                                    http::StatusCode::BAD_REQUEST,
                                                    format!("mare: login failed — {e}"),
                                                ),
                                            };
                                            (status, body, Some(res))
                                        }
                                    }
                                }
                            },
                        )
                        .await;
                        if let Some(res) = outcome {
                            return res;
                        }
                    }
                }
            }
        };
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                let _ = self.in_flight_save.lock().await;
                Err("OAuth login cancelled".to_string())
            }
            res = tokio::time::timeout(timeout, wait) => {
                match res {
                    Ok(inner) => inner,
                    Err(_) => {
                        self.cancel.cancel();
                        let _ = self.in_flight_save.lock().await;
                        Err("timed out waiting for the browser login".to_string())
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "oauth_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "oauth_discovery_tests.rs"]
mod discovery_tests;
