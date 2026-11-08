//! `mare.mcp`: the Model Context Protocol client as a core primitive (SPEC §2, §5.1 builtin
//! `mcp`), on the official Rust SDK `rmcp` — the transport and protocol layer only. The Lua
//! `mcp` plugin does configuration, tool registration (`mcp__<server>__<tool>`) and `/mcp`.
//! Structure follows Codex `codex-rs/rmcp-client` (Apache-2.0 — see THIRD_PARTY_NOTICES.md):
//! stdio servers as child processes, streamable HTTP with static headers or OAuth, and a
//! file-backed OAuth credential store.
//!
//! Lua:
//! - `mare.mcp.connect(spec)` → client. `spec = { command, args?, env?, cwd?, env_include?,
//!   env_exclude? }` (stdio; the environment is the scrubbed parent env, SPEC §3.6 part two.6,
//!   then `env`) or `{ url, headers?, bearer_token?, oauth? }` (streamable HTTP; `oauth = key`
//!   uses the credentials `oauth_begin` stored under that key). `timeout_ms` bounds startup.
//! - `client:tools()` → every tool (all pages) in MCP wire form; `client:call(name, args,
//!   {timeout_ms})` → the `CallToolResult` in wire form; `client:info()`; `client:close()`.
//! - `mare.mcp.oauth_begin(url, key)` → `{url, finish(timeout_ms)}`: open `url` in a browser;
//!   `finish` waits for the loopback redirect and stores the tokens (0600).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mare_shared::lua::{json_to_lua, lua_to_json};
use mlua::{Lua, Table, UserData, UserDataMethods, Value};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use rmcp::transport::auth::{
    AuthClient, AuthError, AuthorizationManager, AuthorizationRequest, CredentialStore, OAuthState, StoredCredentials,
};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use tokio::sync::Mutex;

fn rt_err(e: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(e.to_string())
}

type Service = RunningService<RoleClient, ClientConfig>;

fn client_config() -> ClientConfig {
    ClientConfig::new(ClientCapabilities::default(), Implementation::new("mare", env!("CARGO_PKG_VERSION")))
}

// ---- OAuth credentials: <state>/mcp-oauth/<key>.json, 0600 (Codex keeps them in the keyring
// or a file; mare's other credentials live in files too) ------------------------------------

fn oauth_file(key: &str) -> PathBuf {
    let safe: String =
        key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    mare_shared::paths::state_dir().join("mcp-oauth").join(format!("{safe}.json"))
}

struct FileCredentialStore(PathBuf);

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

/// temp (0600) → fsync → rename, in a 0700 directory
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)?;
    let tmp =
        dir.join(format!(".{}.tmp{}", path.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

async fn auth_manager(url: &str, key: &str) -> Result<AuthorizationManager, String> {
    let loopback = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h == "localhost" || h == "127.0.0.1" || h == "[::1]"))
        .unwrap_or(false);
    // a local development server is on a private address by definition; otherwise rmcp's default
    // refuses metadata/token endpoints that resolve to private ranges
    let mut m = if loopback {
        AuthorizationManager::new_allowing_private_addresses(url).await
    } else {
        AuthorizationManager::new(url).await
    }
    .map_err(|e| e.to_string())?;
    m.set_credential_store(FileCredentialStore(oauth_file(key)));
    Ok(m)
}

// ---- the client ------------------------------------------------------------------------

pub struct McpClient {
    svc: Arc<Mutex<Option<Service>>>,
    info: serde_json::Value,
}

async fn connect(spec: serde_json::Value) -> Result<McpClient, String> {
    let get = |k: &str| spec.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let timeout = Duration::from_millis(spec.get("timeout_ms").and_then(|v| v.as_u64()).unwrap_or(20_000));
    let fut = async {
        if let Some(cmd) = get("command") {
            let mut c = tokio::process::Command::new(&cmd);
            if let Some(args) = spec.get("args").and_then(|a| a.as_array()) {
                c.args(args.iter().filter_map(|a| a.as_str()));
            }
            if let Some(cwd) = get("cwd") {
                c.current_dir(cwd);
            }
            // the scrubbed parent environment (SPEC §3.6 part two.6), then the server's own `env`
            let strs = |k: &str| -> Vec<String> {
                spec.get(k)
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                    .unwrap_or_default()
            };
            let policy = crate::subenv::EnvPolicy { include: strs("env_include"), exclude: strs("env_exclude") };
            c.env_clear();
            c.envs(crate::subenv::scrubbed_parent_env(&policy));
            if let Some(env) = spec.get("env").and_then(|e| e.as_object()) {
                for (k, v) in env {
                    if let Some(v) = v.as_str() {
                        c.env(k, v);
                    }
                }
            }
            c.kill_on_drop(true);
            let (transport, _stderr) = TokioChildProcess::builder(c)
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("starting {cmd}: {e}"))?;
            client_config().serve(transport).await.map_err(|e| e.to_string())
        } else if let Some(url) = get("url") {
            let mut headers = reqwest::header::HeaderMap::new();
            if let Some(h) = spec.get("headers").and_then(|h| h.as_object()) {
                for (k, v) in h {
                    let (Ok(name), Some(Ok(val))) = (
                        reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                        v.as_str().map(reqwest::header::HeaderValue::from_str),
                    ) else {
                        return Err(format!("invalid header {k}"));
                    };
                    headers.insert(name, val);
                }
            }
            // the same client setup as mare.http: proxies, NO_PROXY, system + custom CAs
            let http = crate::http::base_builder()?.default_headers(headers).build().map_err(|e| e.to_string())?;
            let mut cfg = StreamableHttpClientTransportConfig::with_uri(url.clone());
            if let Some(t) = get("bearer_token") {
                cfg = cfg.auth_header(t);
            }
            if let Some(key) = get("oauth") {
                let mut m = auth_manager(&url, &key).await?;
                if !m.initialize_from_store().await.map_err(|e| e.to_string())? {
                    return Err(format!("not logged in to this MCP server — run `/mcp login {key}`"));
                }
                let transport = StreamableHttpClientTransport::with_client(AuthClient::new(http, m), cfg);
                client_config().serve(transport).await.map_err(|e| e.to_string())
            } else {
                let transport = StreamableHttpClientTransport::with_client(http, cfg);
                client_config().serve(transport).await.map_err(|e| e.to_string())
            }
        } else {
            Err("an MCP server needs `command` (stdio) or `url` (streamable HTTP)".into())
        }
    };
    let svc = tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| format!("MCP server did not initialize within {}ms", timeout.as_millis()))??;
    let info = svc.peer_info().map(|i| serde_json::to_value(i).unwrap_or_default()).unwrap_or_default();
    Ok(McpClient { svc: Arc::new(Mutex::new(Some(svc))), info })
}

impl UserData for McpClient {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("info", |lua, this, ()| json_to_lua(lua, &this.info));
        m.add_async_method("tools", |lua, this, ()| async move {
            let guard = this.svc.lock().await;
            let svc = guard.as_ref().ok_or_else(|| rt_err("MCP client is closed"))?;
            let tools = svc.list_all_tools().await.map_err(rt_err)?;
            json_to_lua(&lua, &serde_json::to_value(tools).map_err(rt_err)?)
        });
        m.add_async_method("call", |lua, this, (name, args, opts): (String, Value, Option<Table>)| async move {
            let timeout = opts.and_then(|o| o.get::<Option<u64>>("timeout_ms").ok().flatten()).unwrap_or(120_000);
            let args = match lua_to_json(&lua, args)? {
                serde_json::Value::Object(o) => o,
                serde_json::Value::Null => serde_json::Map::new(),
                _ => return Err(rt_err("MCP tool arguments must be an object")),
            };
            let peer = {
                let guard = this.svc.lock().await;
                guard.as_ref().ok_or_else(|| rt_err("MCP client is closed"))?.peer().clone()
            };
            let params = CallToolRequestParams::new(name.clone()).with_arguments(args);
            let res = tokio::time::timeout(Duration::from_millis(timeout), peer.call_tool(params))
                .await
                .map_err(|_| rt_err(format!("tools/call {name} timed out after {timeout}ms")))?
                .map_err(rt_err)?;
            json_to_lua(&lua, &serde_json::to_value(res).map_err(rt_err)?)
        });
        m.add_async_method("close", |_, this, ()| async move {
            if let Some(svc) = this.svc.lock().await.take() {
                let _ = svc.cancel().await;
            }
            Ok(())
        });
    }
}

// ---- OAuth login (loopback redirect, Codex perform_oauth_login.rs shape) ----------------

pub struct OAuthLogin {
    url: String,
    state: Arc<Mutex<Option<(OAuthState, tokio::net::TcpListener, String)>>>,
}

async fn oauth_begin(server_url: String, key: String) -> Result<OAuthLogin, String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| e.to_string())?;
    let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr().map_err(|e| e.to_string())?.port());
    let manager = auth_manager(&server_url, &key).await?;
    let mut state = OAuthState::Unauthorized(manager);
    state
        .start_authorization(AuthorizationRequest::new(redirect.clone()).with_client_name("mare"))
        .await
        .map_err(|e| e.to_string())?;
    let url = state.get_authorization_url().await.map_err(|e| e.to_string())?;
    Ok(OAuthLogin { url, state: Arc::new(Mutex::new(Some((state, listener, redirect)))) })
}

impl UserData for OAuthLogin {
    fn add_fields<F: mlua::UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("url", |_, this| Ok(this.url.clone()));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_async_method("finish", |_, this, timeout_ms: Option<u64>| async move {
            let Some((mut state, listener, redirect)) = this.state.lock().await.take() else {
                return Err(rt_err("this login was already finished"));
            };
            let wait = async {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                loop {
                    let (mut sock, _) = listener.accept().await.map_err(|e| e.to_string())?;
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.map_err(|e| e.to_string())?;
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                    if !path.starts_with("/callback") {
                        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n").await;
                        continue;
                    }
                    let full = format!("{}{}", redirect.trim_end_matches("/callback"), path);
                    let res = state.handle_callback_url(&full).await.map_err(|e| e.to_string());
                    let body = if res.is_ok() { "mare: logged in — you can close this window" } else { "mare: login failed" };
                    let _ = sock
                        .write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes())
                        .await;
                    return res;
                }
            };
            tokio::time::timeout(Duration::from_millis(timeout_ms.unwrap_or(300_000)), wait)
                .await
                .map_err(|_| rt_err("timed out waiting for the browser login"))?
                .map_err(rt_err)?;
            Ok(())
        });
    }
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set(
        "connect",
        lua.create_async_function(|lua, spec: Value| async move {
            let spec = lua_to_json(&lua, spec)?;
            connect(spec).await.map_err(rt_err)
        })?,
    )?;
    t.set(
        "oauth_begin",
        lua.create_async_function(|_, (url, key): (String, String)| async move {
            oauth_begin(url, key).await.map_err(rt_err)
        })?,
    )?;
    t.set(
        "logout",
        lua.create_function(|_, key: String| {
            let p = oauth_file(&key);
            match std::fs::remove_file(&p) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(rt_err(e)),
            }
        })?,
    )?;
    mare.set("mcp", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn oauth_credentials_round_trip_through_a_private_file() {
        let dir = tempfile::tempdir().unwrap();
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
        store.clear().await.unwrap();
        assert!(store.load().await.unwrap().is_none());
    }

    #[test]
    fn oauth_file_names_are_safe() {
        let p = oauth_file("../evil/name");
        assert_eq!(p.file_name().unwrap(), "___evil_name.json");
    }
}
