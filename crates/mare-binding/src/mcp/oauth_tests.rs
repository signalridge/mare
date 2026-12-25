use super::*;

// ---- shared by the production-path OAuth protection tests ------------------------------

fn seed_store(dir: &tempfile::TempDir, name: &str) -> (FileCredentialStore, rmcp::transport::auth::OAuthTokenResponse) {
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
}

#[test]
fn logout_only_removes_url_keyed_oauth_file() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");

    let url_path = oauth_file_in(&state_dir, "srv", "https://a.example/mcp");
    let old_name_only = state_dir.join("mcp-oauth").join("srv.json");
    std::fs::create_dir_all(url_path.parent().unwrap()).unwrap();
    std::fs::write(&url_path, "{}").unwrap();
    std::fs::write(&old_name_only, "{}").unwrap();

    assert!(logout_in(&state_dir, "srv", Some("https://a.example/mcp")).unwrap());
    assert!(!url_path.exists());
    assert!(old_name_only.exists(), "logout must not touch unhashed <key>.json files");
}

#[tokio::test]
async fn mcp_oauth_callback_surfaces_error_and_description() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let base = "http://127.0.0.1:5555";
    assert_eq!(
        classify_callback_parts("/callback", Some("code=abc&state=xyz"), base, "/callback"),
        Callback::Url(format!("{base}/callback?code=abc&state=xyz"))
    );
    match classify_callback_parts(
        "/callback",
        Some("error=access_denied&error_description=User%20said%20no&state=s"),
        base,
        "/callback",
    ) {
        Callback::Error { message: e, state } => {
            assert!(e.contains("access_denied") && e.contains("User said no"), "{e}");
            assert_eq!(state.as_deref(), Some("s"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(classify_callback_parts("/favicon.ico", None, base, "/callback"), Callback::Other);

    // Hyper path: /favicon.ico returns 404 without producing an outcome, and malformed HTTP is
    // rejected cleanly without invoking the callback handler.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");

    let client = tokio::spawn(async move {
        let mut s1 = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s1.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut resp1 = String::new();
        let _ = s1.read_to_string(&mut resp1).await;

        let mut s2 = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s2.write_all(b"garbage\r\n\r\n").await.unwrap();
        let _ = s2.shutdown().await;
        let mut resp2 = String::new();
        let _ = s2.read_to_string(&mut resp2).await;
        (resp1, resp2)
    });

    let (sock1, _) = listener.accept().await.unwrap();
    let out1: Option<Callback> =
        serve_callback_connection(sock1, &base, "/callback", CALLBACK_READ_TIMEOUT, |cb| async move {
            match cb {
                Callback::Other => (http::StatusCode::NOT_FOUND, String::new(), None),
                other => (http::StatusCode::OK, String::new(), Some(other)),
            }
        })
        .await;
    assert!(out1.is_none(), "non-/callback request must not settle login: {out1:?}");

    let (sock2, _) = listener.accept().await.unwrap();
    let out2: Option<Callback> =
        serve_callback_connection(sock2, &base, "/callback", CALLBACK_READ_TIMEOUT, |cb| async move {
            (http::StatusCode::OK, String::new(), Some(cb))
        })
        .await;
    assert!(out2.is_none(), "malformed HTTP must not invoke callback handler: {out2:?}");

    let (resp1, _resp2) = client.await.unwrap();
    assert!(resp1.starts_with("HTTP/1.1 404"), "unexpected /favicon.ico response: {resp1}");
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
        // the request line arrives in two writes: Hyper must not stop at the first
        s.write_all(b"GET /callback?error=access_denied&error_descr").await.unwrap();
        // sleep-ok: moved unchanged from mcp/oauth.rs; the gap splits the request line across two reads
        tokio::time::sleep(Duration::from_millis(50)).await;
        s.write_all(b"iption=nope HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    });
    let (sock, _) = listener.accept().await.unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let cb = serve_callback_connection(sock, &base, "/callback", CALLBACK_READ_TIMEOUT, |cb| async move {
        match cb {
            Callback::Error { message: e, state } => (
                http::StatusCode::BAD_REQUEST,
                format!("mare: login failed — {e}"),
                Some(Callback::Error { message: e, state }),
            ),
            other => (http::StatusCode::NOT_FOUND, String::new(), Some(other)),
        }
    })
    .await
    .expect("callback error must be returned");
    let Callback::Error { message: e, .. } = cb else { panic!("{cb:?}") };
    assert!(e.contains("access_denied") && e.contains("nope"), "{e}");
    let page = client.await.unwrap();
    assert!(
        page.starts_with("HTTP/1.1 400")
            && page.to_ascii_lowercase().contains("content-type: text/plain; charset=utf-8")
            && page.contains("access_denied")
            && page.contains("nope"),
        "{page}"
    );
}

#[tokio::test]
async fn hyper_callback_enforces_header_read_timeout_and_max_head_size() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");

    // 1. Stalled client that never finishes request headers times out cleanly.
    let stalled = tokio::spawn(async move {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET /callback?code=abc HTTP/1.1\r\nHost: 127.0.0.1\r\n").await.unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
    });
    let (sock, _) = listener.accept().await.unwrap();
    let t0 = std::time::Instant::now();
    let timed_out: Option<Callback> =
        serve_callback_connection(sock, &base, "/callback", Duration::from_millis(100), |cb| async move {
            (http::StatusCode::OK, String::new(), Some(cb))
        })
        .await;
    assert!(timed_out.is_none(), "stalled request must time out without invoking handler");
    assert!(t0.elapsed() < Duration::from_secs(2), "timeout took too long: {:?}", t0.elapsed());
    stalled.await.unwrap();

    // 2. Oversized request head (> 64 KiB) is rejected by Hyper without invoking callback handler.
    let oversized = tokio::spawn(async move {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let pad = "a".repeat(CALLBACK_MAX_HEAD_BYTES + 4096);
        let req = format!("GET /callback?code=abc HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Pad: {pad}\r\n\r\n");
        let _ = s.write_all(req.as_bytes()).await;
        let _ = s.shutdown().await;
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp).await;
        resp
    });
    let (sock, _) = listener.accept().await.unwrap();
    let big_out: Option<Callback> =
        serve_callback_connection(sock, &base, "/callback", CALLBACK_READ_TIMEOUT, |cb| async move {
            (http::StatusCode::OK, String::new(), Some(cb))
        })
        .await;
    assert!(big_out.is_none(), "oversized request head must not reach callback handler");
    let resp = oversized.await.unwrap();
    assert!(resp.is_empty() || resp.starts_with("HTTP/1.1 431") || resp.starts_with("HTTP/1.1 400"), "{resp}");
}

#[tokio::test]
async fn file_credential_store_invalidates_only_matching_rejected_generation() {
    let dir = tempfile::tempdir().unwrap();
    let store = FileCredentialStore(dir.path().join("mcp-oauth").join("gen.json"));

    let gen1: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": "client-1",
        "token_response": {
            "access_token": "acc-1",
            "token_type": "Bearer",
            "expires_in": 60,
            "refresh_token": "rt-1"
        },
        "granted_scopes": ["mcp:read"],
        "token_received_at": 100
    }))
    .unwrap();
    let gen2: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": "client-1",
        "token_response": {
            "access_token": "acc-2",
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": "rt-2"
        },
        "granted_scopes": ["mcp:read"],
        "token_received_at": 200
    }))
    .unwrap();

    // 1. If a newer generation was saved before a stale rejection runs, keep the newer generation.
    store.save(gen2.clone()).await.unwrap();
    store.on_refresh_token_rejected(&gen1).await.unwrap();
    let kept = store.load().await.unwrap().expect("newer credential generation must remain on disk");
    assert_eq!(kept.token_received_at, Some(200));

    // 2. When the rejected credentials match the active generation on disk, clear them.
    store.on_refresh_token_rejected(&gen2).await.unwrap();
    assert!(store.load().await.unwrap().is_none(), "matching rejected credential generation must be cleared");
}

#[tokio::test]
async fn oauth_http_clients_records_retry_after_on_429_and_clears_on_success() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        for idx in 0..2 {
            let Ok((mut s, _)) = listener.accept().await else { break };
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let (status, extra, body) = if idx == 0 {
                ("429 Too Many Requests", "Retry-After: 7\r\n", r#"{"error":"temporarily_unavailable"}"#)
            } else {
                (
                    "200 OK",
                    "",
                    r#"{"access_token":"fresh","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-2"}"#,
                )
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    let origin = format!("http://127.0.0.1:{port}");
    let base = url::Url::parse(&format!("{origin}/mcp")).unwrap();
    let observer = Arc::new(RefreshObserver::default());
    let clients = OAuthHttpClients::build(&base, true, None, &|_| None, observer.clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = FileCredentialStore(dir.path().join("mcp-oauth").join("retry-after.json"));
    let seeded: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": "test-client",
        "token_response": {
            "access_token": "old",
            "token_type": "Bearer",
            "expires_in": 1,
            "refresh_token": "rt-1"
        },
        "granted_scopes": [],
        "token_received_at": 1
    }))
    .unwrap();
    store.save(seeded).await.unwrap();

    let mut mgr = AuthorizationManager::new_with_oauth_http_client(base.as_str(), Arc::new(clients)).await.unwrap();
    mgr.set_credential_store(ObservedCredentialStore::new(store, observer.clone()));
    let meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
        "issuer": origin,
        "authorization_endpoint": format!("{origin}/authorize"),
        "token_endpoint": format!("{origin}/token"),
        "code_challenge_methods_supported": ["S256"]
    }))
    .unwrap();
    mgr.set_metadata(meta);
    assert!(mgr.initialize_from_store().await.unwrap());

    let err = mgr.refresh_token().await.unwrap_err();
    assert!(matches!(err, AuthError::TokenRefreshFailed(_)), "expected TokenRefreshFailed, got {err:?}");
    assert_eq!(observer.take_retry_after_ms(), Some(7000));
    assert!(!observer.take_rejected(), "429 throttling must not mark refresh token rejected");

    mgr.refresh_token().await.unwrap();
    assert_eq!(observer.take_retry_after_ms(), None);
    srv.abort();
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
    //    redirect-policy error as "OAuth metadata discovery failed for...").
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
    let redir_err = match begin(format!("http://127.0.0.1:{redir_port}/mcp"), "srv".into(), OAuthOpts::default()).await
    {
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
        r#"{{"issuer":"http://127.0.0.1:{ok_port}/mcp","authorization_endpoint":"http://127.0.0.1:{ok_port}/authorize","token_endpoint":"http://127.0.0.1:{ok_port}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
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
    for k in [
        "PATH",
        "TMPDIR",
        "MARE_TMPDIR",
        "TEMP",
        "TMP",
        "SystemRoot",
        "SYSTEMROOT",
        "windir",
        "USERPROFILE",
        "HOME",
        "MARE_HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_STATE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
    ] {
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

/// The production OAuth path keeps rmcp's address policy, so link-local metadata endpoints
/// (169.254.169.254 and its IPv4-mapped IPv6 form) are refused with DisallowedAddress before any
/// connection, for registration and for refresh. Child of [`run_link_local_child`] only.
#[tokio::test]
#[ignore = "runs as a child of oauth_production_path_preserves_rmcp_network_and_redirect_protections"]
async fn link_local_oauth_endpoints_are_refused_before_any_connection() {
    use std::sync::atomic::Ordering;
    assert_eq!(std::env::var(LINK_LOCAL_CHILD).as_deref(), Ok("1"), "only runs in its cleared-environment child");
    let home = std::path::PathBuf::from(std::env::var_os("HOME").expect("isolated HOME"));
    let root = home.parent().expect("isolated home root");
    for (name, child) in
        [("MARE_HOME", "mare"), ("USERPROFILE", "home"), ("APPDATA", "appdata"), ("LOCALAPPDATA", "local-appdata")]
    {
        assert_eq!(std::env::var_os(name).map(std::path::PathBuf::from), Some(root.join(child)), "{name}");
    }
    crate::test_home::assert_xdg(root);
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY", "REQUEST_METHOD"] {
        assert!(std::env::var_os(name).is_none(), "{name} must be cleared in the child");
    }
    let (local_port, local_hits, local_srv) = token_fixture().await;
    // SAFETY: this child process runs this one test, before any client is built.
    unsafe { std::env::set_var("HTTP_PROXY", format!("http://127.0.0.1:{local_port}")) };
    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    mare_shared::private::testing::open_to_everyone(dir.path());

    let (store_ll, tok_ll) = seed_store(&dir, "linklocal.json");
    store_ll.save(StoredCredentials::new("test-client".into(), Some(tok_ll), vec![], None)).await.unwrap();
    let mut ll_mgr =
        auth_manager_with_mode("https://example.com/mcp", "srv-ll", AuthManagerMode::ProductionPathNoOfflineGuard)
            .await
            .unwrap();
    let ll_meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
        "issuer": "https://example.com/mcp",
        "authorization_endpoint": "https://example.com/authorize",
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
    assert_eq!(local_hits.load(Ordering::SeqCst), 0, "filtered 169.254.169.254 must not even reach the local proxy");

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
        "https://example.com/mcp",
        "srv-ll-unfilt",
        AuthManagerMode::ProductionPathNoOfflineGuard,
    )
    .await
    .unwrap();
    ll_unfilt_mgr.with_client(unfiltered_http).unwrap();
    ll_unfilt_mgr.set_metadata(ll_meta);
    ll_unfilt_mgr.configure_client_id("test-client").unwrap();
    ll_unfilt_mgr.set_credential_store(store_ll_unfilt);
    ll_unfilt_mgr.register_client("mare", "http://127.0.0.1/cb", &[]).await.expect(
        "removing MetadataAddressResolver filter must allow 169.254.169.254 registration through local proxy fixture",
    );
    let (store_ll_unfilt_tok, tok_ll_unfilt_tok) = seed_store(&dir, "linklocal-unfilt-tok.json");
    store_ll_unfilt_tok
        .save(StoredCredentials::new("bypassed-client".into(), Some(tok_ll_unfilt_tok), vec![], None))
        .await
        .unwrap();
    ll_unfilt_mgr.set_credential_store(store_ll_unfilt_tok);
    ll_unfilt_mgr
        .refresh_token()
        .await
        .expect("removing MetadataAddressResolver filter must allow 169.254.169.254 token through local proxy fixture");
    assert_eq!(
        local_hits.load(Ordering::SeqCst),
        2,
        "without the filter both requests reach the local proxy, not 169.254.169.254"
    );

    // IPv4-mapped IPv6 link-local ([::ffff:169.254.169.254]) must also be rejected by ll_mgr's
    // MetadataAddressResolver without hitting local_srv.
    let v6_ll_meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
        "issuer": "https://example.com/mcp",
        "authorization_endpoint": "https://example.com/authorize",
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
    assert_eq!(local_hits.load(Ordering::SeqCst), 2, "filtered [::ffff:169.254.169.254] must not hit local fixture");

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
    let mut nonpub_mgr =
        auth_manager_with_mode("https://example.com/mcp", "srv-nonpub", AuthManagerMode::ProductionPathNoOfflineGuard)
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
        AuthManagerMode::ProductionPathNoOfflineGuard,
    )
    .await
    .unwrap();
    nonpub_unfilt_mgr.with_client(unfiltered_http.clone()).unwrap();
    nonpub_unfilt_mgr.set_metadata(nonpub_meta);
    nonpub_unfilt_mgr.configure_client_id("test-client").unwrap();
    nonpub_unfilt_mgr.set_credential_store(store_nonpub_unfilt);
    nonpub_unfilt_mgr
        .register_client("mare", "http://127.0.0.1/cb", &[])
        .await
        .expect("removing MetadataAddressResolver filter must allow registration_endpoint through to local fixture");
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
        assert_eq!(token_hits.load(Ordering::SeqCst), 1, "expected /token to be called once for {status_line}: {err}");
        assert_eq!(
            redirected_hits.load(Ordering::SeqCst),
            0,
            "redirected token endpoint must never be hit for {status_line}: {err}"
        );
    }

    // Offline guard must still be active after production-path checks complete.
    assert!(crate::http::offline_guard_active(), "process-wide offline guard must still be active");
}

#[tokio::test]
async fn two_processes_refreshing_oauth_concurrently_do_not_overwrite_with_stale_token() {
    const CHILD_URL: &str = "MARE_TEST_OAUTH_RACE_URL";
    if let Ok(url) = std::env::var(CHILD_URL) {
        let mut mgr = auth_manager(&url, "srv-race").await.unwrap();
        let meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
            "issuer": url,
            "authorization_endpoint": format!("{url}/authorize"),
            "token_endpoint": format!("{url}/token"),
            "response_types_supported": ["code"]
        }))
        .unwrap();
        mgr.set_metadata(meta);
        assert!(mgr.initialize_from_store().await.unwrap(), "seeded credentials must initialize");
        {
            use std::io::Write;
            println!("READY");
            let _ = std::io::stdout().flush();
        }
        mgr.refresh_token().await.unwrap();
        std::process::exit(0);
    }

    use std::io::BufRead;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    mare_shared::private::testing::open_to_everyone(dir.path());

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}/mcp");
    let cred_path = {
        let h = sha2::Sha256::digest(base_url.trim_end_matches('/').as_bytes());
        let hex = hex::encode(&h[..8]);
        dir.path().join("state").join("mcp-oauth").join(format!("srv-race-{hex}.json"))
    };
    let seeded: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": "test-client",
        "token_response": {
            "access_token": "acc-1",
            "token_type": "Bearer",
            "expires_in": 1,
            "refresh_token": "rt-1"
        },
        "granted_scopes": [],
        "token_received_at": 0,
        "issuer": base_url
    }))
    .unwrap();
    write_private(&cred_path, &serde_json::to_vec_pretty(&seeded).unwrap()).unwrap();

    let req1_seen = Arc::new(tokio::sync::Notify::new());
    let req2_seen = Arc::new(tokio::sync::Notify::new());
    let release_req1 = Arc::new(tokio::sync::Notify::new());
    let seen_refresh_tokens = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    let srv_req1 = req1_seen.clone();
    let srv_req2 = req2_seen.clone();
    let srv_rel1 = release_req1.clone();
    let srv_tokens = seen_refresh_tokens.clone();
    let srv = tokio::spawn(async move {
        let mut seq = 0usize;
        let mut handles = Vec::new();
        while seq < 2 {
            let Ok((mut s, _)) = listener.accept().await else { break };
            seq += 1;
            let idx = seq;
            let req1 = srv_req1.clone();
            let req2 = srv_req2.clone();
            let rel1 = srv_rel1.clone();
            let tokens = srv_tokens.clone();
            handles.push(tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = s.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        let content_len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
                            })
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + content_len {
                            let body = &buf[pos + 4..pos + 4 + content_len];
                            let rt = url::form_urlencoded::parse(body)
                                .find_map(|(k, v)| (k == "refresh_token").then(|| v.into_owned()))
                                .unwrap_or_default();
                            tokens.lock().unwrap().push(rt.clone());
                            let resp_body = if idx == 1 {
                                req1.notify_one();
                                rel1.notified().await;
                                r#"{"access_token":"acc-2","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-2"}"#
                            } else {
                                req2.notify_one();
                                if rt == "rt-2" {
                                    r#"{"access_token":"acc-3","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-3"}"#
                                } else {
                                    // Uncoordinated second caller still held old refresh token `rt-1`.
                                    r#"{"access_token":"acc-stale","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-stale"}"#
                                }
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let _ = s.write_all(resp.as_bytes()).await;
                            break;
                        }
                    }
                }
            }));
        }
        for h in handles {
            let _ = h.await;
        }
    });

    struct SpawnedChild {
        ready_rx: tokio::sync::oneshot::Receiver<()>,
        done: tokio::task::JoinHandle<(std::process::ExitStatus, String, String)>,
    }

    let spawn_child = |url: &str, home: &std::path::Path| -> SpawnedChild {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mcp::oauth::tests::two_processes_refreshing_oauth_concurrently_do_not_overwrite_with_stale_token",
                "--nocapture",
            ])
            .env(CHILD_URL, url)
            .env("MARE_HOME", home)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let done = tokio::task::spawn_blocking(move || {
            let err_handle = std::thread::spawn(move || std::io::read_to_string(stderr).unwrap_or_default());
            let mut out = String::new();
            let mut ready_tx = Some(ready_tx);
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if line.trim_end() == "READY"
                    && let Some(tx) = ready_tx.take()
                {
                    let _ = tx.send(());
                }
                out.push_str(&line);
                line.clear();
            }
            let status = child.wait().unwrap();
            let err = err_handle.join().unwrap_or_default();
            (status, out, err)
        });
        SpawnedChild { ready_rx, done }
    };

    let c1 = spawn_child(&base_url, dir.path());
    if tokio::time::timeout(Duration::from_secs(10), req1_seen.notified()).await.is_err() {
        srv.abort();
        let (st, out, err) = c1.done.await.unwrap();
        panic!("child 1 never hit /token (status={st}):\nstdout:\n{out}\nstderr:\n{err}");
    }

    let mut c2 = spawn_child(&base_url, dir.path());
    if tokio::time::timeout(Duration::from_secs(10), &mut c2.ready_rx).await.is_err() {
        release_req1.notify_one();
        srv.abort();
        let (st2, out2, err2) = c2.done.await.unwrap();
        panic!("child 2 never reached refresh_token() ready barrier (status={st2}):\nstdout:\n{out2}\nstderr:\n{err2}");
    }
    let concurrent_overlap = tokio::time::timeout(Duration::from_millis(250), req2_seen.notified()).await.is_ok();

    release_req1.notify_one();
    let (st1, out1, err1) = c1.done.await.unwrap();
    let (st2, out2, err2) = c2.done.await.unwrap();
    if !st1.success() || !st2.success() {
        srv.abort();
        panic!("child process failed:\nc1 ({st1}): {out1}\n{err1}\nc2 ({st2}): {out2}\n{err2}");
    }
    srv.await.unwrap();

    assert!(
        !concurrent_overlap,
        "second process reached /token while first process still held the refresh critical section"
    );

    let tokens = seen_refresh_tokens.lock().unwrap().clone();
    assert_eq!(
        tokens,
        vec!["rt-1".to_string(), "rt-2".to_string()],
        "expected serialized refresh tokens, got: {tokens:?}"
    );

    let final_bytes = std::fs::read(&cred_path).unwrap();
    let final_json: serde_json::Value = serde_json::from_slice(&final_bytes).unwrap();
    assert_eq!(final_json["token_response"]["access_token"], "acc-3", "{final_json}");
    assert_eq!(final_json["token_response"]["refresh_token"], "rt-3", "{final_json}");
}

#[tokio::test]
async fn refresh_guard_times_out_with_credential_store_error_when_lock_file_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = seed_store(&dir, "srv-timeout.json");
    let lock_path = mare_shared::paths::sibling_lock_path(&store.0);
    mare_shared::private::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let held =
        mare_shared::private::open(std::fs::OpenOptions::new().create(true).truncate(false).write(true), &lock_path)
            .unwrap();
    held.lock().unwrap();

    let err = match store.acquire_refresh_guard_with(Duration::from_millis(40)).await {
        Ok(_) => panic!("contended OAuth lock must time out"),
        Err(err) => err,
    };
    assert!(
        matches!(err, AuthError::CredentialStoreError(ref msg) if msg.contains("timed out waiting for OAuth refresh lock")),
        "unexpected lock timeout error: {err:?}"
    );

    // Releasing the held lock allows immediate re-acquisition with private permissions intact.
    drop(held);
    let guard = store.acquire_refresh_guard_with(Duration::from_millis(250)).await.expect("re-acquire after release");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&lock_path), 0o600);
        assert_eq!(mode(lock_path.parent().unwrap()), 0o700);
    }
    #[cfg(windows)]
    {
        assert_eq!(mare_shared::private::check(&lock_path), Ok(()));
        assert_eq!(mare_shared::private::check(lock_path.parent().unwrap()), Ok(()));
    }
    drop(guard);
}

#[tokio::test]
async fn in_process_refresh_lock_serializes_and_times_out_for_missing_parent_dir() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    mare_shared::private::testing::open_to_everyone(dir.path());
    let missing_parent = dir.path().join("fresh-oauth-dir");
    let cred_path = missing_parent.join("srv-inproc.json");
    let store = FileCredentialStore(cred_path.clone());

    let guard1 = store.acquire_refresh_guard_with(Duration::from_millis(250)).await.unwrap();
    let err = match store.acquire_refresh_guard_with(Duration::from_millis(40)).await {
        Ok(_) => panic!("contended in-process mutex must time out"),
        Err(err) => err,
    };
    assert!(
        matches!(err, AuthError::CredentialStoreError(ref msg) if msg.contains("timed out waiting for in-process OAuth refresh lock")),
        "unexpected in-process lock timeout error: {err:?}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&mare_shared::paths::sibling_lock_path(&cred_path)), 0o600);
        assert_eq!(mode(&missing_parent), 0o700);
    }
    drop(guard1);

    let guard2 = store.acquire_refresh_guard_with(Duration::from_millis(250)).await.expect("re-acquire after drop");
    drop(guard2);
}

#[tokio::test]
async fn refresh_guard_recovers_after_lock_holder_process_exits() {
    const CHILD_LOCK: &str = "MARE_TEST_OAUTH_HOLD_EXIT_PATH";
    if let Ok(path) = std::env::var(CHILD_LOCK) {
        let p = std::path::PathBuf::from(path);
        if let Some(dir) = p.parent() {
            mare_shared::private::create_dir_all(dir).unwrap();
        }
        let f = mare_shared::private::open(std::fs::OpenOptions::new().create(true).truncate(false).write(true), &p)
            .unwrap();
        f.lock().unwrap();
        {
            use std::io::Write;
            println!("HELD");
            let _ = std::io::stdout().flush();
        }
        // Hold lock until parent observes contention and closes stdin.
        let mut sink = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut sink);
        std::process::exit(0);
    }

    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    let cred_path = dir.path().join("state").join("mcp-oauth").join("srv-exit.json");
    let lock_path = mare_shared::paths::sibling_lock_path(&cred_path);
    let store = FileCredentialStore(cred_path);

    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "mcp::oauth::tests::refresh_guard_recovers_after_lock_holder_process_exits", "--nocapture"])
        .env(CHILD_LOCK, &lock_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let child_stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let waiter = tokio::task::spawn_blocking(move || {
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        let mut out = String::new();
        let mut tx = Some(tx);
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if line.trim_end() == "HELD"
                && let Some(tx) = tx.take()
            {
                let _ = tx.send(());
            }
            out.push_str(&line);
            line.clear();
        }
        let status = child.wait().unwrap();
        assert!(tx.is_none(), "child exited before holding lock (status={status}):\n{out}");
        status
    });
    tokio::time::timeout(Duration::from_secs(5), rx).await.unwrap().unwrap();
    let contended = mare_shared::private::testing::watch_contended(&lock_path);
    let acquire_fut = store.acquire_refresh_guard_with(Duration::from_secs(5));
    tokio::pin!(acquire_fut);
    tokio::select! {
        _ = contended.wait() => {}
        res = &mut acquire_fut => panic!("expected lock contention while child holds lock: {}", res.is_ok()),
    }
    drop(child_stdin);
    let guard = acquire_fut.await.expect("must recover once holder exits");
    drop(guard);
    assert!(waiter.await.unwrap().success());
}

#[test]
fn oauth_opts_from_json_accepts_snake_case_only() {
    let snake = serde_json::json!({
        "scopes": ["read", "write"],
        "client_id": "cid",
        "client_secret": "csec",
        "client_name": "cname",
        "callback_port": 8765,
        "auth_server_metadata_url": "https://auth.example.com/.well-known/oauth-authorization-server"
    });
    let parsed = OAuthOpts::from_json(Some(&snake));
    assert_eq!(parsed.scopes, vec!["read", "write"]);
    assert_eq!(parsed.client_id.as_deref(), Some("cid"));
    assert_eq!(parsed.client_secret.as_deref(), Some("csec"));
    assert_eq!(parsed.client_name.as_deref(), Some("cname"));
    assert_eq!(parsed.callback_port, Some(8765));
    assert_eq!(
        parsed.auth_server_metadata_url.as_deref(),
        Some("https://auth.example.com/.well-known/oauth-authorization-server")
    );

    let camel = serde_json::json!({
        "scope": "read write",
        "clientId": "cid",
        "clientSecret": "csec",
        "clientName": "cname",
        "callbackPort": 8765,
        "authServerMetadataUrl": "https://auth.example.com/.well-known/oauth-authorization-server"
    });
    let ignored = OAuthOpts::from_json(Some(&camel));
    assert!(ignored.scopes.is_empty(), "legacy `scope` alias must be ignored");
    assert_eq!(ignored.client_id, None);
    assert_eq!(ignored.client_secret, None);
    assert_eq!(ignored.client_name, None);
    assert_eq!(ignored.callback_port, None);
    assert_eq!(ignored.auth_server_metadata_url, None);
}

/// `OAuthLogin` honors explicit `scopes`, `client_secret`,
/// `callback_port`, `auth_server_metadata_url` override, and accepts callbacks on `::1` when IPv6
/// loopback is available.
#[tokio::test]
async fn oauth_begin_and_finish_honor_scopes_client_secret_callback_port_metadata_override_and_ipv6() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let srv = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let srv_port = srv.local_addr().unwrap().port();
    let seen_reqs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_srv = seen_reqs.clone();

    let meta_body = format!(
        r#"{{"issuer":"http://127.0.0.1:{srv_port}","authorization_endpoint":"http://127.0.0.1:{srv_port}/authorize","token_endpoint":"http://127.0.0.1:{srv_port}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
    );
    let token_body = r#"{"access_token":"tok-opts","token_type":"Bearer","expires_in":3600}"#;

    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = srv.accept().await else { break };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = sock.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let head = String::from_utf8_lossy(&buf[..pos]);
                    for line in head.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_len
                {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&buf).into_owned();
            seen_srv.lock().unwrap().push(req.clone());
            let first = req.lines().next().unwrap_or("");
            let (status, body) = if first.starts_with("GET /custom-meta") {
                ("200 OK", meta_body.as_str())
            } else if first.starts_with("POST /token") {
                ("200 OK", token_body)
            } else {
                ("404 Not Found", "")
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    // Pick a free callback port for `callback_port`.
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let cb_port = probe.local_addr().unwrap().port();
    drop(probe);

    let opts = OAuthOpts {
        scopes: vec!["mcp:read".into(), "mcp:write".into()],
        client_id: Some("pre-client".into()),
        client_secret: Some("super-secret-xyz".into()),
        client_name: Some("mare-test".into()),
        callback_port: Some(cb_port),
        auth_server_metadata_url: Some(format!("http://127.0.0.1:{srv_port}/custom-meta")),
        ca_bundle: None,
    };

    let cred_dir = tempfile::tempdir().unwrap();
    let server_url = format!("http://127.0.0.1:{srv_port}/mcp");
    let mut login = begin(server_url.clone(), "opts-test".into(), opts).await.unwrap();
    let default_cred_path = login.cred_path.clone();
    login.cred_path = cred_dir.path().join("opts-test.json");
    assert_eq!(login.redirect, format!("http://127.0.0.1:{cb_port}/callback"));
    let parsed = reqwest::Url::parse(&login.url).unwrap();
    let params: std::collections::HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    let scope = params.get("scope").cloned().unwrap_or_default();
    assert!(scope.contains("mcp:read") && scope.contains("mcp:write"), "scopes missing in auth URL: {}", login.url);
    assert_eq!(params.get("client_id").map(String::as_str), Some("pre-client"));
    let state = params.get("state").cloned().expect("state parameter");

    // Verify ::1 listener was also bound whenever IPv6 loopback is available on the host, and
    // deliver the callback over ::1 if bound (otherwise 127.0.0.1).
    let ipv6_bound = {
        let guard = login.state.lock().unwrap();
        guard.as_ref().map(|(_, ls)| ls.len()).unwrap_or(0) >= 2
    };
    let cb_path = format!("/callback?code=code-42&state={state}");
    let cb_task = tokio::spawn(async move {
        let mut stream = if ipv6_bound {
            tokio::net::TcpStream::connect(("::1", cb_port)).await.unwrap()
        } else {
            tokio::net::TcpStream::connect(("127.0.0.1", cb_port)).await.unwrap()
        };
        let req = format!("GET {cb_path} HTTP/1.1\r\nHost: localhost:{cb_port}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;
    });

    login.finish(Duration::from_secs(5)).await.unwrap();
    cb_task.await.unwrap();
    server_task.abort();
    let _ = std::fs::remove_file(&default_cred_path);
    let _ = std::fs::remove_file(mare_shared::paths::sibling_lock_path(&default_cred_path));

    let reqs = seen_reqs.lock().unwrap().clone();
    assert!(reqs.iter().any(|r| r.starts_with("GET /custom-meta")), "metadata URL override must be fetched: {reqs:?}");
    assert!(
        !reqs.iter().any(|r| r.contains("/.well-known/oauth-authorization-server")),
        "well-known metadata must not be queried when auth_server_metadata_url is set: {reqs:?}"
    );
    let token_req = reqs.iter().find(|r| r.starts_with("POST /token")).expect("token exchange request");
    assert!(
        token_req.contains("super-secret-xyz") || token_req.contains("cHJlLWNsaWVudDpzdXBlci1zZWNyZXQteHl6"),
        "client_secret must be transmitted to token endpoint: {token_req}"
    );
}

#[tokio::test]
async fn oauth_callback_listener_ignores_mismatched_state_error_and_completes_valid_callback() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let srv_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let srv_port = srv_listener.local_addr().unwrap().port();
    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = srv_listener.accept().await else { break };
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let first = req.lines().next().unwrap_or("");
            let (status, body) = if first.starts_with("GET /meta") {
                (
                    "200 OK",
                    format!(
                        r#"{{"issuer":"http://127.0.0.1:{srv_port}","authorization_endpoint":"http://127.0.0.1:{srv_port}/authorize","token_endpoint":"http://127.0.0.1:{srv_port}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                    ),
                )
            } else if first.starts_with("POST /token") {
                ("200 OK", r#"{"access_token":"tok-good","token_type":"Bearer","expires_in":3600}"#.into())
            } else {
                ("404 Not Found", String::new())
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let cb_port = probe.local_addr().unwrap().port();
    drop(probe);

    let opts = OAuthOpts {
        scopes: vec!["mcp:read".into()],
        client_id: Some("state-check-client".into()),
        client_secret: None,
        client_name: Some("mare-test".into()),
        callback_port: Some(cb_port),
        auth_server_metadata_url: Some(format!("http://127.0.0.1:{srv_port}/meta")),
        ca_bundle: None,
    };
    let cred_dir = tempfile::tempdir().unwrap();
    let mut login = begin(format!("http://127.0.0.1:{srv_port}/mcp"), "state-check".into(), opts).await.unwrap();
    let default_cred_path = login.cred_path.clone();
    login.cred_path = cred_dir.path().join("state-check.json");
    let expected_state = url_state_param(&login.url).expect("authorization url must include state");

    let cb_task = tokio::spawn(async move {
        // 1. Spoofed error callback with wrong state must be rejected (400) without ending the login.
        let mut s1 = tokio::net::TcpStream::connect(("127.0.0.1", cb_port)).await.unwrap();
        s1.write_all(b"GET /callback?error=access_denied&state=wrong-state HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp1 = String::new();
        let _ = s1.read_to_string(&mut resp1).await;

        // 2. Spoofed error callback with missing state must also be rejected without ending the login.
        let mut s2 = tokio::net::TcpStream::connect(("127.0.0.1", cb_port)).await.unwrap();
        s2.write_all(b"GET /callback?error=access_denied HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp2 = String::new();
        let _ = s2.read_to_string(&mut resp2).await;

        // 3. Legitimate callback with matching state succeeds.
        let mut s3 = tokio::net::TcpStream::connect(("127.0.0.1", cb_port)).await.unwrap();
        let req3 = format!(
            "GET /callback?code=ok-code&state={expected_state} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        );
        s3.write_all(req3.as_bytes()).await.unwrap();
        let mut resp3 = String::new();
        let _ = s3.read_to_string(&mut resp3).await;
        (resp1, resp2, resp3)
    });

    login.finish(Duration::from_secs(5)).await.expect("valid callback after spoofed errors must succeed");
    let (r1, r2, r3) = cb_task.await.unwrap();
    server_task.abort();
    let _ = std::fs::remove_file(&default_cred_path);
    let _ = std::fs::remove_file(mare_shared::paths::sibling_lock_path(&default_cred_path));
    assert!(r1.starts_with("HTTP/1.1 400") && r1.contains("invalid OAuth state"), "{r1}");
    assert!(r2.starts_with("HTTP/1.1 400") && r2.contains("invalid OAuth state"), "{r2}");
    assert!(r3.starts_with("HTTP/1.1 200"), "{r3}");
}

#[tokio::test]
async fn oauth_discovery_normalizes_challenge_and_ignores_lookalike_resource_metadata() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Decoy "other-origin" server that must NEVER be contacted during discovery.
    let (evil_port, evil_hits, evil_srv) = token_fixture().await;

    // 1. Scope-only challenge with a cross-origin lookalike `x_resource_metadata` parameter must
    //    be refused before rmcp's fallback probe can contact `evil_port`.
    let srv1 = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port1 = srv1.local_addr().unwrap().port();
    let task1 = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = srv1.accept().await else { break };
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            let resp = if first.starts_with("GET /mcp ") {
                format!(
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer x_resource_metadata=\"http://127.0.0.1:{evil_port}/evil\", scope=\"mcp:read\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            };
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });
    let opts1 = OAuthOpts { client_id: Some("norm-client-1".into()), ..Default::default() };
    let err1 = begin(format!("http://127.0.0.1:{port1}/mcp"), "norm1".into(), opts1)
        .await
        .err()
        .expect("cross-origin lookalike x_resource_metadata must be refused");
    task1.abort();
    assert!(err1.contains("another origin"), "expected cross-origin refusal, got: {err1}");
    assert_eq!(evil_hits.load(Ordering::SeqCst), 0, "lookalike x_resource_metadata must not be fetched");

    // 2. Same-origin `resource_metadata` preceded by a same-origin lookalike `x_resource_metadata`:
    //    normalization strips the lookalike so rmcp fetches `/prm` and NEVER `/decoy`.
    let prm_hits = Arc::new(AtomicUsize::new(0));
    let decoy_hits = Arc::new(AtomicUsize::new(0));
    let prm_hits_srv = prm_hits.clone();
    let decoy_hits_srv = decoy_hits.clone();
    let srv2 = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port2 = srv2.local_addr().unwrap().port();
    let task2 = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = srv2.accept().await else { break };
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            let resp = if first.starts_with("GET /mcp ") {
                format!(
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer x_resource_metadata=\"http://127.0.0.1:{port2}/decoy\", resource_metadata=\"http://127.0.0.1:{port2}/prm\", scope=\"mcp:read\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else if first.starts_with("GET /decoy ") {
                decoy_hits_srv.fetch_add(1, Ordering::SeqCst);
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else if first.starts_with("GET /prm ") {
                prm_hits_srv.fetch_add(1, Ordering::SeqCst);
                let body = format!(
                    r#"{{"resource":"http://127.0.0.1:{port2}/mcp","authorization_servers":["http://127.0.0.1:{port2}"]}}"#
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else if first.starts_with("GET /.well-known/oauth-authorization-server") {
                let body = format!(
                    r#"{{"issuer":"http://127.0.0.1:{port2}","authorization_endpoint":"http://127.0.0.1:{port2}/authorize","token_endpoint":"http://127.0.0.1:{port2}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                );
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
    let opts2 = OAuthOpts { client_id: Some("norm-client-2".into()), ..Default::default() };
    let login2 = begin(format!("http://127.0.0.1:{port2}/mcp"), "norm2".into(), opts2).await.unwrap();
    task2.abort();
    evil_srv.abort();
    assert_eq!(evil_hits.load(Ordering::SeqCst), 0, "other-origin decoy must never be fetched");
    assert_eq!(decoy_hits.load(Ordering::SeqCst), 0, "lookalike x_resource_metadata must be stripped before rmcp");
    assert_eq!(prm_hits.load(Ordering::SeqCst), 1, "validated same-origin PRM URL must be fetched");
    assert!(login2.url.starts_with(&format!("http://127.0.0.1:{port2}/authorize")), "{}", login2.url);
    assert!(login2.url.contains("scope=mcp%3Aread"), "scope must be preserved: {}", login2.url);

    // 3. Quote injection in challenge parameters is refused.
    assert!(
        format_normalized_challenge(None, Some("mcp:read\", resource_metadata=\"https://other.example/prm")).is_err(),
        "parameter containing double quote must be rejected"
    );
}

// ---- configured CA roots on the OAuth path (#234) ----------------------------------------

/// A test CA and the leaf certificates it signs, generated once per test process. Apple platforms
/// reject TLS server certificates whose validity exceeds 825 days, so these live 30 days from the
/// run instead of being long-lived fixtures.
struct TestTls {
    ca_pem: String,
    loopback: TestLeaf,
    private_as: TestLeaf,
}

struct TestLeaf {
    certs: Vec<rustls::pki_types::CertificateDer<'static>>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
}

fn test_tls() -> &'static TestTls {
    static TLS: std::sync::OnceLock<TestTls> = std::sync::OnceLock::new();
    TLS.get_or_init(|| {
        let now = time::OffsetDateTime::now_utc();
        let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.distinguished_name.push(rcgen::DnType::CommonName, "mare test oauth CA");
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign, rcgen::KeyUsagePurpose::CrlSign];
        ca.not_before = now - time::Duration::days(1);
        ca.not_after = now + time::Duration::days(30);
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca_pem = ca.self_signed(&ca_key).unwrap().pem();
        let issuer = rcgen::Issuer::from_params(&ca, ca_key);
        TestTls {
            ca_pem,
            loopback: test_leaf(&issuer, &["127.0.0.1", "localhost"]),
            private_as: test_leaf(&issuer, &["10.9.8.7"]),
        }
    })
}

fn test_leaf(issuer: &rcgen::Issuer<'_, rcgen::KeyPair>, sans: &[&str]) -> TestLeaf {
    let now = time::OffsetDateTime::now_utc();
    let mut params = rcgen::CertificateParams::new(sans.iter().map(|san| san.to_string()).collect::<Vec<_>>()).unwrap();
    params.distinguished_name.push(rcgen::DnType::CommonName, sans[0]);
    params.is_ca = rcgen::IsCa::ExplicitNoCa;
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(30);
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, issuer).unwrap();
    TestLeaf {
        certs: vec![cert.der().clone()],
        key: rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
    }
}

/// One HTTPS request answered by [`tls_server`].
struct TlsRequest<'a> {
    method: &'a str,
    path: &'a str,
    headers: &'a str,
    body: &'a str,
}

/// The answer to one [`TlsRequest`]: status line, extra headers, body.
type TlsAnswer = dyn Fn(u16, &TlsRequest<'_>) -> (String, String, String) + Send + Sync + 'static;

fn tls_acceptor(leaf: &TestLeaf) -> tokio_rustls::TlsAcceptor {
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(leaf.certs.clone(), leaf.key.clone_key())
        .unwrap();
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

/// A one-request-per-connection HTTPS server. The whole request head and its `Content-Length`
/// body are read before `answer` runs.
async fn tls_server(leaf: &TestLeaf, answer: Arc<TlsAnswer>) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let acceptor = tls_acceptor(leaf);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else { break };
            let acceptor = acceptor.clone();
            let answer = answer.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let head_end = loop {
                    let n = tls.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                        break pos;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                let body_start = head_end + 4;
                let content_length = head
                    .lines()
                    .skip(1)
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().parse().ok()).flatten()
                    })
                    .unwrap_or(0usize);
                while buf.len() < body_start + content_length {
                    let n = tls.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let mut line = head.lines().next().unwrap_or("").split_whitespace();
                let method = line.next().unwrap_or("").to_string();
                let path = line.next().unwrap_or("").split('?').next().unwrap_or("").to_string();
                let body = String::from_utf8_lossy(&buf[body_start..]).into_owned();
                let request = TlsRequest { method: &method, path: &path, headers: &head, body: &body };
                let (status, headers, resp_body) = answer(port, &request);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = tls.write_all(resp.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    (port, server)
}

/// A local HTTPS OAuth fixture signed by the [`test_tls`] CA: `/mcp` challenges with a
/// same-origin `resource_metadata` pointer, and `/prm` names this server as the authorization
/// server.
async fn https_oauth_fixture() -> (u16, tokio::task::JoinHandle<()>) {
    https_oauth_fixture_with(None, None).await
}

/// Like [`https_oauth_fixture`], with optional metadata endpoint overrides; `/register` redirects
/// (307) to `/register-real`, which returns a dynamic client registration.
async fn https_oauth_fixture_with(
    token_endpoint: Option<String>,
    registration_endpoint: Option<String>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let token_endpoint = Arc::new(token_endpoint);
    let registration_endpoint = Arc::new(registration_endpoint);
    tls_server(
        &test_tls().loopback,
        Arc::new(move |port, req| {
            let origin = format!("https://127.0.0.1:{port}");
            let token = token_endpoint.clone().as_deref().map(str::to_string).unwrap_or_else(|| format!("{origin}/token"));
            let registration = registration_endpoint
                .clone()
                .as_deref()
                .map(str::to_string)
                .unwrap_or_else(|| format!("{origin}/register"));
            match (req.method, req.path) {
                ("GET", "/mcp") => (
                    "401 Unauthorized".to_string(),
                    format!("WWW-Authenticate: Bearer resource_metadata=\"{origin}/prm\"\r\n"),
                    String::new(),
                ),
                ("GET", "/prm") => (
                    "200 OK".to_string(),
                    String::new(),
                    format!(r#"{{"resource":"{origin}/mcp","authorization_servers":["{origin}"]}}"#),
                ),
                ("GET", "/.well-known/oauth-authorization-server") => (
                    "200 OK".to_string(),
                    String::new(),
                    format!(
                        r#"{{"issuer":"{origin}","authorization_endpoint":"{origin}/authorize","token_endpoint":"{token}","registration_endpoint":"{registration}","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                    ),
                ),
                ("POST", "/register") => (
                    "307 Temporary Redirect".to_string(),
                    format!("Location: {origin}/register-real\r\n"),
                    String::new(),
                ),
                ("POST", "/register-real") => (
                    "201 Created".to_string(),
                    String::new(),
                    r#"{"client_id":"dynamic-client","redirect_uris":["http://127.0.0.1/callback"],"token_endpoint_auth_method":"none"}"#.to_string(),
                ),
                ("POST", "/token") => (
                    "200 OK".to_string(),
                    String::new(),
                    r#"{"access_token":"ca-access","token_type":"Bearer","refresh_token":"rt-ca"}"#.to_string(),
                ),
                _ => ("404 Not Found".to_string(), String::new(), String::new()),
            }
        }),
    )
    .await
}

fn write_test_ca(dir: &tempfile::TempDir) -> String {
    let ca = dir.path().join("oauth-test-ca.pem");
    std::fs::write(&ca, &test_tls().ca_pem).unwrap();
    ca.to_string_lossy().into_owned()
}

/// The manager's metadata address policy matches rmcp's MetadataAddressResolver (which a custom
/// HTTP client replaces): a public resource never reaches loopback, private or link-local
/// endpoints, while a loopback resource keeps its local endpoints.
#[test]
fn oauth_address_policy_blocks_internal_endpoints_for_public_resources() {
    let env = |_: &str| None;
    let public =
        OAuthAddressPolicy::for_resource(&url::Url::parse("https://mcp.example.test/mcp").unwrap(), false, &env);
    for blocked in [
        "http://127.0.0.1:9/token",
        "http://10.0.0.1/token",
        "http://169.254.169.254/token",
        "http://[::1]:9/token",
        "http://[::ffff:127.0.0.1]/token",
        "http://[64:ff9b::a00:1]/token",
    ] {
        assert!(!public.allows_url(&url::Url::parse(blocked).unwrap()), "{blocked} must be refused");
    }
    assert!(public.allows_url(&url::Url::parse("https://auth.example.test/token").unwrap()));
    assert!(public.allows_url(&url::Url::parse("https://8.8.8.8/token").unwrap()));

    let local = OAuthAddressPolicy::for_resource(&url::Url::parse("http://127.0.0.1:9000/mcp").unwrap(), false, &env);
    assert!(local.allows_url(&url::Url::parse("http://127.0.0.1:9001/token").unwrap()));
    assert!(!local.allows_url(&url::Url::parse("http://169.254.169.254/token").unwrap()));
}

/// Login-side discovery with `tls.ca_bundle`: `begin` probes the server, follows the same-origin
/// protected resource metadata and fetches the authorization server metadata over HTTPS signed by
/// the configured CA.
#[tokio::test]
async fn oauth_login_discovery_uses_the_configured_ca_bundle() {
    let (port, server) = https_oauth_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let opts = OAuthOpts { client_id: Some("ca-client".into()), ca_bundle: Some(ca), ..Default::default() };
    let login = begin(format!("https://127.0.0.1:{port}/mcp"), "ca-login".into(), opts).await;
    server.abort();
    let login = login.expect("OAuth login discovery must trust the server's tls.ca_bundle");
    assert!(login.url.starts_with(&format!("https://127.0.0.1:{port}/authorize")), "{}", login.url);
}

/// Refresh with `tls.ca_bundle`: the token endpoint is HTTPS signed by the configured CA, exactly
/// like the transport client built by `conn_transport::http_client`.
#[tokio::test]
async fn oauth_refresh_uses_the_configured_ca_bundle() {
    let (port, server) = https_oauth_fixture().await;
    let origin = format!("https://127.0.0.1:{port}");
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);

    let (store, token_resp) = seed_store(&dir, "ca-refresh.json");
    store.save(StoredCredentials::new("test-client".into(), Some(token_resp), vec![], None)).await.unwrap();
    let mut mgr = auth_manager_with_ca(&format!("{origin}/mcp"), "ca-refresh", Some(&ca)).await.unwrap();
    mgr.set_metadata(
        serde_json::from_value(serde_json::json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"]
        }))
        .unwrap(),
    );
    mgr.set_credential_store(store);
    assert!(mgr.initialize_from_store().await.unwrap());
    let refreshed = mgr.refresh_token().await.expect("token refresh must trust the server's tls.ca_bundle");
    server.abort();
    assert_eq!(serde_json::to_value(&refreshed).unwrap()["access_token"], "ca-access");
}

/// `MARE_CA_CERTIFICATE` applies to OAuth refresh like every other mare HTTP client.
#[tokio::test]
async fn oauth_refresh_uses_mare_ca_certificate() {
    let (port, server) = https_oauth_fixture().await;
    let origin = format!("https://127.0.0.1:{port}");
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let env = move |k: &str| {
        if k == crate::cacerts::MARE_CA_VAR {
            Some(ca.clone())
        } else {
            std::env::var(k).ok().filter(|v| !v.trim().is_empty())
        }
    };

    let (store, token_resp) = seed_store(&dir, "env-ca-refresh.json");
    store.save(StoredCredentials::new("test-client".into(), Some(token_resp), vec![], None)).await.unwrap();
    let mut mgr = auth_manager_with_env(
        &format!("{origin}/mcp"),
        "env-ca-refresh",
        AuthManagerMode::ProductionPathNoOfflineGuard,
        None,
        &env,
    )
    .await
    .unwrap();
    mgr.set_metadata(
        serde_json::from_value(serde_json::json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"]
        }))
        .unwrap(),
    );
    mgr.set_credential_store(store);
    assert!(mgr.initialize_from_store().await.unwrap());
    let refreshed = mgr.refresh_token().await.expect("token refresh must trust MARE_CA_CERTIFICATE");
    server.abort();
    assert_eq!(serde_json::to_value(&refreshed).unwrap()["access_token"], "ca-access");
}

// ---- private-IP authorization server on a loopback resource (#234 must-fix) --------------

/// A loopback MCP resource (certificate for `127.0.0.1`) whose protected resource metadata
/// names `as_servers` as the authorization servers, in order.
async fn https_loopback_fixture_naming(as_servers: Vec<String>) -> (u16, tokio::task::JoinHandle<()>) {
    let as_servers = Arc::new(as_servers);
    tls_server(
        &test_tls().loopback,
        Arc::new(move |port, req| {
            let origin = format!("https://127.0.0.1:{port}");
            match (req.method, req.path) {
                ("GET", "/mcp") => (
                    "401 Unauthorized".to_string(),
                    format!("WWW-Authenticate: Bearer resource_metadata=\"{origin}/prm\"\r\n"),
                    String::new(),
                ),
                ("GET", "/prm") => (
                    "200 OK".to_string(),
                    String::new(),
                    format!(
                        r#"{{"resource":"{origin}/mcp","authorization_servers":{}}}"#,
                        serde_json::to_string(&*as_servers).unwrap()
                    ),
                ),
                _ => ("404 Not Found".to_string(), String::new(), String::new()),
            }
        }),
    )
    .await
}

/// An authorization server reached at `https://{host}:{port}` (its certificate's SAN must match
/// `host`); records the `resource` form parameter of every token request.
async fn https_as_fixture(
    host: &'static str,
    leaf: &TestLeaf,
    token_resources: Arc<std::sync::Mutex<Vec<String>>>,
    requests: Arc<std::sync::atomic::AtomicUsize>,
) -> (u16, tokio::task::JoinHandle<()>) {
    tls_server(
        leaf,
        Arc::new(move |port, req| {
            use std::sync::atomic::Ordering;
            requests.fetch_add(1, Ordering::SeqCst);
            let origin = format!("https://{host}:{port}");
            match (req.method, req.path) {
                ("GET", "/.well-known/oauth-authorization-server") => (
                    "200 OK".to_string(),
                    String::new(),
                    format!(
                        r#"{{"issuer":"{origin}","authorization_endpoint":"{origin}/authorize","token_endpoint":"{origin}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                    ),
                ),
                ("POST", "/token") => {
                    let resource = url::form_urlencoded::parse(req.body.as_bytes())
                        .find(|(k, _)| k == "resource")
                        .map(|(_, v)| v.into_owned())
                        .unwrap_or_default();
                    token_resources.lock().unwrap().push(resource);
                    (
                        "200 OK".to_string(),
                        String::new(),
                        r#"{"access_token":"private-access","token_type":"Bearer","refresh_token":"rt-private"}"#.to_string(),
                    )
                }
                _ => ("404 Not Found".to_string(), String::new(), String::new()),
            }
        }),
    )
    .await
}

/// A CONNECT proxy on loopback: each tunnel is forwarded to `127.0.0.1` on the CONNECT target's
/// port, so a test can reach a private IP literal without owning that address.
async fn connect_proxy() -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = client.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let Some(first) = head.lines().next() else { return };
                let Some(target) = first.strip_prefix("CONNECT ") else {
                    let _ = client.write_all(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n").await;
                    return;
                };
                let Some(port) = target.rsplit(':').next().and_then(|p| p.trim_end_matches(" HTTP/1.1").parse().ok())
                else {
                    return;
                };
                let Ok(mut upstream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else { return };
                let _ = client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    (port, server)
}

/// A TLS MCP server that needs OAuth: a GET challenge for discovery, protected-resource and
/// authorization-server metadata, a token endpoint, and a streamable-HTTP initialize handshake.
/// Counts token and initialize requests.
#[derive(Default)]
struct McpFixtureState {
    token_hits: std::sync::atomic::AtomicUsize,
    init_hits: std::sync::atomic::AtomicUsize,
}

async fn https_mcp_fixture(state: Arc<McpFixtureState>) -> (u16, tokio::task::JoinHandle<()>) {
    use std::sync::atomic::Ordering;

    tls_server(
        &test_tls().loopback,
        Arc::new(move |port, req| {
            let origin = format!("https://127.0.0.1:{port}");
            let authenticated = req.headers.to_ascii_lowercase().contains("authorization:");
            match (req.method, req.path) {
                ("GET", "/mcp") if !authenticated => (
                    "401 Unauthorized".to_string(),
                    format!("WWW-Authenticate: Bearer resource_metadata=\"{origin}/prm\"\r\n"),
                    String::new(),
                ),
                ("GET", "/mcp") => ("405 Method Not Allowed".to_string(), String::new(), String::new()),
                ("GET", "/prm") => (
                    "200 OK".to_string(),
                    String::new(),
                    format!(
                        r#"{{"resource":"{origin}/mcp","authorization_servers":["{origin}"],"scopes_supported":["mcp:read"]}}"#
                    ),
                ),
                ("GET", "/.well-known/oauth-authorization-server") => (
                    "200 OK".to_string(),
                    String::new(),
                    // The registration endpoint is advertised but never used: the stored, pre-registered
                    // client must still reconnect, refresh and initialize.
                    format!(
                        r#"{{"issuer":"{origin}","authorization_endpoint":"{origin}/authorize","token_endpoint":"{origin}/token","registration_endpoint":"https://169.254.169.254/register","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                    ),
                ),
                ("POST", "/token") => {
                    state.token_hits.fetch_add(1, Ordering::SeqCst);
                    (
                        "200 OK".to_string(),
                        String::new(),
                        r#"{"access_token":"ca-access","token_type":"Bearer","refresh_token":"rt-ca"}"#.to_string(),
                    )
                }
                ("POST", "/mcp") => {
                    let request: serde_json::Value =
                        serde_json::from_str(req.body).unwrap_or(serde_json::Value::Null);
                    if request["method"] == "initialize" {
                        state.init_hits.fetch_add(1, Ordering::SeqCst);
                        (
                            "200 OK".to_string(),
                            "Mcp-Session-Id: ca-session\r\n".to_string(),
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": request["id"],
                                "result": {
                                    "protocolVersion": "2025-03-26",
                                    "capabilities": {},
                                    "serverInfo": {"name": "ca-mcp", "version": "1"}
                                }
                            })
                            .to_string(),
                        )
                    } else {
                        ("202 Accepted".to_string(), String::new(), String::new())
                    }
                }
                _ => ("404 Not Found".to_string(), String::new(), String::new()),
            }
        }),
    )
    .await
}

const PRIVATE_AS_CHILD: &str = "MARE_TEST_PRIVATE_AS_CHILD";

/// Runs [`loopback_resource_discovers_private_ip_authorization_server_child`] in a child process
/// whose environment is cleared, so the child's own `HTTPS_PROXY` / `NO_PROXY` are the only
/// proxy settings seen by any client (no lower-case twins).
fn run_private_as_child() {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["--exact", "mcp::oauth::tests::loopback_resource_discovers_private_ip_authorization_server_child"])
        .args(["--ignored", "--nocapture", "--test-threads=1"])
        .env_clear()
        .env(PRIVATE_AS_CHILD, "1");
    for k in [
        "PATH",
        "TMPDIR",
        "MARE_TMPDIR",
        "TEMP",
        "TMP",
        "SystemRoot",
        "SYSTEMROOT",
        "windir",
        "USERPROFILE",
        "HOME",
        "MARE_HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_STATE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
    ] {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "private-AS child failed ({}):\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A loopback MCP resource naming a private IP authorization server is discovered, refreshed and
/// keeps the protected resource's `resource` (the case
/// `AuthorizationManager::new_allowing_private_addresses` covered before a custom CA client was
/// installed). Runs in a cleared child only ([`run_private_as_child`]).
#[tokio::test]
#[ignore = "runs as a child of oauth_loopback_resource_discovers_a_private_ip_authorization_server"]
async fn loopback_resource_discovers_private_ip_authorization_server_child() {
    assert_eq!(std::env::var(PRIVATE_AS_CHILD).as_deref(), Ok("1"), "only runs in its cleared-environment child");
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let token_resources = Arc::new(std::sync::Mutex::new(Vec::new()));
    let as_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (as_port, as_srv) =
        https_as_fixture("10.9.8.7", &test_tls().private_as, token_resources.clone(), as_requests.clone()).await;
    let (base_port, base_srv) = https_loopback_fixture_naming(vec![format!("https://10.9.8.7:{as_port}")]).await;
    let (proxy_port, proxy) = connect_proxy().await;
    // SAFETY: this child process runs this one test, before any client is built.
    unsafe {
        std::env::set_var("HTTPS_PROXY", format!("http://127.0.0.1:{proxy_port}"));
        std::env::set_var("https_proxy", format!("http://127.0.0.1:{proxy_port}"));
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    }

    let server_url = format!("https://127.0.0.1:{base_port}/mcp");
    let mut mgr = auth_manager_with_ca(&server_url, "private-as", Some(&ca)).await.unwrap();
    let (store, token_resp) = seed_store(&dir, "private-as.json");
    store.save(StoredCredentials::new("test-client".into(), Some(token_resp), vec![], None)).await.unwrap();
    mgr.set_credential_store(store);
    let opts = OAuthOpts { ca_bundle: Some(ca.clone()), ..Default::default() };
    discover(&mut mgr, &server_url, &opts, &process_env, false)
        .await
        .expect("a loopback resource must discover a private IP authorization server");
    assert!(mgr.initialize_from_store().await.unwrap());
    mgr.refresh_token().await.expect("refresh must reach the private IP token endpoint");
    let resources = token_resources.lock().unwrap().clone();
    assert_eq!(resources, vec![server_url.clone()], "the protected resource's `resource` must survive discovery");
    assert!(
        as_requests.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "the private IP authorization server must be discovered"
    );
    base_srv.abort();
    as_srv.abort();

    // Two declared authorization servers, private first and public second: rmcp's original
    // policy uses the first usable one in declaration order. A discovery that only retries
    // after every candidate failed would skip the private one and use the public one.
    let private_resources = Arc::new(std::sync::Mutex::new(Vec::new()));
    let public_resources = Arc::new(std::sync::Mutex::new(Vec::new()));
    let private_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let public_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (private_port, private_srv) =
        https_as_fixture("10.9.8.7", &test_tls().private_as, private_resources.clone(), private_requests.clone()).await;
    let (public_port, public_srv) =
        https_as_fixture("127.0.0.1", &test_tls().loopback, public_resources.clone(), public_requests.clone()).await;
    let (base_port, base_srv) = https_loopback_fixture_naming(vec![
        format!("https://10.9.8.7:{private_port}"),
        format!("https://127.0.0.1:{public_port}"),
    ])
    .await;
    let server_url = format!("https://127.0.0.1:{base_port}/mcp");
    let mut mgr = auth_manager_with_ca(&server_url, "private-as-order", Some(&ca)).await.unwrap();
    let (store, token_resp) = seed_store(&dir, "private-as-order.json");
    store.save(StoredCredentials::new("test-client".into(), Some(token_resp), vec![], None)).await.unwrap();
    mgr.set_credential_store(store);
    discover(&mut mgr, &server_url, &opts, &process_env, false)
        .await
        .expect("the first declared authorization server must be discovered");
    assert!(mgr.initialize_from_store().await.unwrap());
    mgr.refresh_token().await.expect("refresh must reach the first declared authorization server");
    assert_eq!(
        private_resources.lock().unwrap().clone(),
        vec![server_url],
        "the first declared (private) authorization server must be used"
    );
    assert!(public_resources.lock().unwrap().is_empty(), "the later public authorization server must not be used");
    assert!(private_requests.load(std::sync::atomic::Ordering::SeqCst) > 0, "the first server must be discovered");
    assert_eq!(
        public_requests.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the later public authorization server must receive no discovery request"
    );

    base_srv.abort();
    private_srv.abort();
    public_srv.abort();
    proxy.abort();
}

#[tokio::test]
async fn oauth_loopback_resource_discovers_a_private_ip_authorization_server() {
    run_private_as_child();
}

// ---- complete login + reconnect flow with the configured CA roots ------------------------

/// `/mcp login` with `tls.ca_bundle`: begin, browser callback, authorization code exchange, saved
/// token, reconnect and refresh.
#[tokio::test]
async fn oauth_login_exchange_reconnect_and_refresh_use_the_configured_ca_bundle() {
    let (port, server) = https_oauth_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let server_url = format!("https://127.0.0.1:{port}/mcp");
    let opts = OAuthOpts { client_id: Some("ca-client".into()), ca_bundle: Some(ca.clone()), ..Default::default() };

    let mut login = begin(server_url.clone(), "ca-flow".into(), opts.clone()).await.unwrap();
    let default_cred_path = login.cred_path.clone();
    login.cred_path = dir.path().join("mcp-oauth").join("ca-flow.json");
    let state = url_state_param(&login.url).expect("authorization URL must carry state");
    login.paste(format!("{}?code=code-ca&state={state}", login.redirect));
    login.finish(Duration::from_secs(10)).await.expect("authorization code exchange must trust tls.ca_bundle");
    assert!(
        FileCredentialStore(default_cred_path.clone()).load_present().await.unwrap(),
        "the authorization code exchange must save the token"
    );
    // keep the saved token in this test's directory and leave the shared state dir clean
    let cred_path = dir.path().join("mcp-oauth").join("ca-flow-reconnect.json");
    std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();
    std::fs::copy(&default_cred_path, &cred_path).unwrap();
    let _ = std::fs::remove_file(&default_cred_path);
    let _ = std::fs::remove_file(mare_shared::paths::sibling_lock_path(&default_cred_path));

    // reconnect: a fresh manager, as connect_http builds it, discovers, loads the stored token
    // and refreshes it — all over HTTPS signed by the configured CA.
    let mut mgr = auth_manager_with_ca(&server_url, "ca-flow", Some(&ca)).await.unwrap();
    mgr.set_credential_store(FileCredentialStore(cred_path));
    discover(&mut mgr, &server_url, &opts, &process_env, false).await.unwrap();
    assert!(mgr.initialize_from_store().await.unwrap());
    let refreshed = mgr.refresh_token().await.expect("refresh must trust tls.ca_bundle");
    server.abort();
    assert_eq!(serde_json::to_value(&refreshed).unwrap()["access_token"], "ca-access");
}

/// Discovery with `MARE_CA_CERTIFICATE` (probe, protected resource metadata and authorization
/// server metadata) uses the environment trust root like every other mare HTTP client.
#[tokio::test]
async fn oauth_discovery_uses_mare_ca_certificate() {
    let (port, server) = https_oauth_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let env = move |k: &str| {
        if k == crate::cacerts::MARE_CA_VAR {
            Some(ca.clone())
        } else {
            std::env::var(k).ok().filter(|v| !v.trim().is_empty())
        }
    };
    let server_url = format!("https://127.0.0.1:{port}/mcp");
    let mut mgr = auth_manager_with_env(
        &server_url,
        "env-ca-discovery",
        AuthManagerMode::ProductionPathNoOfflineGuard,
        None,
        &env,
    )
    .await
    .unwrap();
    let opts = OAuthOpts { client_id: Some("env-ca-client".into()), ..Default::default() };
    discover(&mut mgr, &server_url, &opts, &env, false).await.expect("OAuth discovery must trust MARE_CA_CERTIFICATE");
    server.abort();
}

/// An explicitly configured empty `tls.ca_bundle` stays a configuration error (the path is read,
/// not treated as unset).
#[tokio::test]
async fn oauth_empty_ca_bundle_is_an_error() {
    let err = match auth_manager_with_ca("https://127.0.0.1:1/mcp", "empty-ca", Some("")).await {
        Ok(_) => panic!("an empty tls.ca_bundle must be an error"),
        Err(err) => err,
    };
    assert!(err.contains("tls.ca_bundle"), "{err}");
}

/// The configured `tls.ca_bundle` reaches the real connect path: `connect_http` on a spec built
/// from configuration, with an expired stored token, must discover, refresh and initialize over
/// the CA-signed server. The metadata advertises an unused link-local registration endpoint; a
/// pre-registered stored client must not be refused for it (passing `register = true` on the
/// reconnect path fails this test). Removing the spec's CA from the OAuth options or the
/// transport client also fails it.
#[tokio::test]
async fn oauth_connect_uses_the_spec_ca_bundle_for_discovery_refresh_and_transport() {
    use std::sync::atomic::Ordering;

    let state = Arc::new(McpFixtureState::default());
    let (port, server) = https_mcp_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let url = format!("https://127.0.0.1:{port}/mcp");
    let key = "ca-connect";
    let cred_path = oauth_file(key, &url);
    let token: rmcp::transport::auth::OAuthTokenResponse = serde_json::from_value(serde_json::json!({
        "access_token": "stale-token", "token_type": "Bearer", "refresh_token": "rt-1", "expires_in": 1
    }))
    .unwrap();
    FileCredentialStore(cred_path.clone())
        .save(StoredCredentials::new("test-client".into(), Some(token), vec![], Some(1)))
        .await
        .unwrap();

    let spec = crate::mcp::conn::Spec::parse(serde_json::json!({
        "name": key,
        "url": url,
        "oauth": true,
        "tls": { "ca_bundle": ca }
    }))
    .unwrap();
    let inner = crate::mcp::conn::Inner::new(spec, None);
    let connected = crate::mcp::conn_transport::connect_http(
        &inner.spec,
        inner.handler(),
        std::time::Instant::now() + Duration::from_secs(10),
    )
    .await;
    let _ = std::fs::remove_file(&cred_path);
    let _ = std::fs::remove_file(mare_shared::paths::sibling_lock_path(&cred_path));
    server.abort();
    let service =
        connected.expect("connect_http must use the spec tls.ca_bundle for OAuth discovery, refresh and transport");
    assert!(state.token_hits.load(Ordering::SeqCst) >= 1, "the expired token must refresh over the configured CA");
    assert!(state.init_hits.load(Ordering::SeqCst) >= 1, "the MCP initialize must reach the server");
    drop(service);
}

/// Client-called OAuth endpoints must pass the metadata address policy even when the manager's
/// client cannot run rmcp's per-request filter (`with_client` on the private-allowing manager).
#[test]
fn oauth_metadata_addresses_follow_the_used_endpoints_only() {
    let env = |_: &str| None;
    for token_endpoint in ["https://169.254.169.254/token", "https://[::ffff:169.254.169.254]/token"] {
        let meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
            "issuer": "http://127.0.0.1:9/mcp",
            "authorization_endpoint": "http://127.0.0.1:9/authorize",
            "token_endpoint": token_endpoint,
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"]
        }))
        .unwrap();
        let err = check_metadata_addresses("http://127.0.0.1:9/mcp", &meta, &env, false).unwrap_err();
        assert!(err.contains("token_endpoint") && err.contains("not allowed"), "{token_endpoint}: {err}");
    }

    // A link-local registration endpoint is only refused when dynamic registration will run.
    let meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
        "issuer": "http://127.0.0.1:9/mcp",
        "authorization_endpoint": "http://127.0.0.1:9/authorize",
        "token_endpoint": "http://127.0.0.1:9/token",
        "registration_endpoint": "https://169.254.169.254/register",
        "revocation_endpoint": "https://169.254.169.254/revoke",
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"]
    }))
    .unwrap();
    assert!(
        check_metadata_addresses("http://127.0.0.1:9/mcp", &meta, &env, false).is_ok(),
        "a pre-registered client must not be refused for an unused registration endpoint"
    );
    assert!(check_metadata_addresses("http://127.0.0.1:9/mcp", &meta, &env, true).is_err());

    // Non-loopback resources keep the adapter's per-request check; nothing is refused up front.
    assert!(check_metadata_addresses("https://mcp.example.test/mcp", &meta, &env, true).is_ok());
}

/// The loopback manager's raw client skips the adapter, so its endpoints' proxy is judged up front,
/// from the variables as reqwest reads them: a set but blank `HTTPS_PROXY` hides `https_proxy`.
#[test]
fn oauth_loopback_endpoints_judge_the_proxy_reqwest_would_use() {
    let meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
        "issuer": "http://127.0.0.1:9/mcp",
        "authorization_endpoint": "https://auth.example.com/authorize",
        "token_endpoint": "https://auth.example.com/token",
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"]
    }))
    .unwrap();
    let check = || check_metadata_addresses("http://127.0.0.1:9/mcp", &meta, &crate::cacerts::process_env, false);
    // SAFETY: nextest runs each test in its own process, and this synchronous test starts no thread.
    unsafe {
        for k in crate::proxyenv::PROXY_VARS.iter().chain(&["NO_PROXY", "no_proxy"]) {
            std::env::remove_var(k);
        }
        std::env::set_var("HTTPS_PROXY", "socks5://127.0.0.1:1080");
    }
    let err = check().unwrap_err();
    assert!(err.contains("token_endpoint: HTTPS_PROXY=socks5://127.0.0.1:1080: SOCKS proxies"), "{err}");
    // Windows environment names are case-insensitive, so the two casings can't differ there.
    #[cfg(not(windows))]
    {
        // SAFETY: as above.
        unsafe {
            std::env::set_var("HTTPS_PROXY", "");
            std::env::set_var("https_proxy", "socks5://127.0.0.1:1080");
        }
        assert!(check().is_ok(), "reqwest takes the blank HTTPS_PROXY, never https_proxy");
    }
}

/// rmcp's loopback discovery fetches metadata through the raw client unchecked, so that client's
/// proxies are judged from the raw process environment for any host when it is built: a `pac+` or
/// `socks://` value hyper-util drops would otherwise be a silent direct connection.
#[tokio::test]
async fn oauth_loopback_client_refuses_a_proxy_value_that_would_go_direct() {
    let mode = AuthManagerMode::ProductionPathNoOfflineGuard;
    let mut cases = vec![
        (&[("HTTP_PROXY", "pac+http://127.0.0.1:1/proxy")][..], "HTTP_PROXY=pac+http://127.0.0.1:1/proxy: PAC files"),
        // Windows reads `https_proxy` back under the uppercase name
        (&[("https_proxy", "socks://127.0.0.1:1080/")], "=socks://127.0.0.1:1080/: SOCKS proxies"),
    ];
    // reqwest takes the blank HTTP_PROXY, so http falls back to the SOCKS ALL_PROXY; Windows
    // environment names are case-insensitive, so the two casings can't differ there
    if cfg!(not(windows)) {
        cases.push((
            &[
                ("HTTPS_PROXY", "http://p:1"),
                ("HTTP_PROXY", ""),
                ("http_proxy", "http://p:1"),
                ("ALL_PROXY", "socks://x:1"),
            ],
            "ALL_PROXY=socks://x:1: SOCKS proxies",
        ));
    }
    for (vars, want) in cases {
        // SAFETY: nextest runs each test in its own process.
        unsafe {
            for name in crate::proxyenv::PROXY_VARS.iter().chain(&["NO_PROXY", "no_proxy"]) {
                std::env::remove_var(name);
            }
            for (k, v) in vars {
                std::env::set_var(k, v);
            }
        }
        let err = auth_manager_with_env("http://127.0.0.1:9/mcp", "pac", mode, None, &|_| None).await.err().unwrap();
        assert!(err.contains(want), "{err}");
    }
}

/// Dynamic client registration for a loopback resource still follows its redirects (rmcp asks
/// for `Follow` only here), while token exchange and refresh stay `Stop`.
#[tokio::test]
async fn oauth_login_dynamic_registration_follows_redirects_for_a_loopback_resource() {
    let (port, server) = https_oauth_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let opts = OAuthOpts { ca_bundle: Some(ca), ..Default::default() };
    let login = begin(format!("https://127.0.0.1:{port}/mcp"), "dyn-reg".into(), opts).await;
    server.abort();
    let login = login.expect("dynamic client registration must follow its 307 redirect");
    assert!(login.url.starts_with(&format!("https://127.0.0.1:{port}/authorize")), "{}", login.url);
}

/// A pre-registered client must not be refused because an authorization server advertises an
/// unused registration endpoint on a blocked address.
#[tokio::test]
async fn oauth_login_preregistered_ignores_an_unused_link_local_registration_endpoint() {
    let (port, server) = https_oauth_fixture_with(None, Some("https://169.254.169.254/register".into())).await;
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let opts = OAuthOpts { client_id: Some("pre-client".into()), ca_bundle: Some(ca), ..Default::default() };
    let login = begin(format!("https://127.0.0.1:{port}/mcp"), "prereg".into(), opts).await;
    server.abort();
    let login = login.expect("an unused registration endpoint must not refuse the metadata");
    assert!(login.url.starts_with(&format!("https://127.0.0.1:{port}/authorize")), "{}", login.url);
}

/// The loopback manager's client carries no per-request address filter, so a link-local token
/// endpoint is refused when the metadata is applied, before any token request.
#[tokio::test]
async fn oauth_discover_refuses_link_local_token_endpoint_for_a_loopback_resource() {
    let (port, server) = https_oauth_fixture_with(Some("https://169.254.169.254/token".into()), None).await;
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let server_url = format!("https://127.0.0.1:{port}/mcp");
    let mut mgr = auth_manager_with_ca(&server_url, "ll-token", Some(&ca)).await.unwrap();
    let opts = OAuthOpts { ca_bundle: Some(ca), ..Default::default() };
    let err = discover(&mut mgr, &server_url, &opts, &process_env, false).await.unwrap_err();
    server.abort();
    assert!(err.contains("token_endpoint") && err.contains("not allowed"), "{err}");
}

#[tokio::test]
async fn repro_610_mcp_ca_bundle_accepts_trusted_self_signed_ca_leaf() {
    let now = time::OffsetDateTime::now_utc();
    let mut params = rcgen::CertificateParams::new(vec!["127.0.0.1".into(), "localhost".into()]).unwrap();
    params.distinguished_name.push(rcgen::DnType::CommonName, "127.0.0.1");
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature, rcgen::KeyUsagePurpose::KeyCertSign];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(30);
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    let ca_pem = cert.pem();
    let leaf = TestLeaf {
        certs: vec![cert.der().clone()],
        key: rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
    };

    let (port, server) = tls_server(
        &leaf,
        Arc::new(move |port, req| {
            let origin = format!("https://127.0.0.1:{port}");
            match (req.method, req.path) {
                ("GET", "/mcp") => (
                    "401 Unauthorized".to_string(),
                    format!("WWW-Authenticate: Bearer resource_metadata=\"{origin}/prm\"\r\n"),
                    String::new(),
                ),
                ("GET", "/prm") => (
                    "200 OK".to_string(),
                    String::new(),
                    format!(r#"{{"resource":"{origin}/mcp","authorization_servers":["{origin}"]}}"#),
                ),
                ("GET", "/.well-known/oauth-authorization-server") => (
                    "200 OK".to_string(),
                    String::new(),
                    format!(
                        r#"{{"issuer":"{origin}","authorization_endpoint":"{origin}/authorize","token_endpoint":"{origin}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                    ),
                ),
                ("GET", "/health") => ("200 OK".to_string(), String::new(), r#"{"ok":true}"#.to_string()),
                _ => ("404 Not Found".to_string(), String::new(), String::new()),
            }
        }),
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let ca_path = dir.path().join("self-signed-ca.pem");
    std::fs::write(&ca_path, &ca_pem).unwrap();
    let ca = ca_path.display().to_string();

    // 1. OAuth discovery (`probe_challenge` + `fetch_metadata`) trusts the self-signed CA:TRUE leaf via tls.ca_bundle.
    let opts =
        OAuthOpts { client_id: Some("ca-leaf-client".into()), ca_bundle: Some(ca.clone()), ..Default::default() };
    let login = begin(format!("https://127.0.0.1:{port}/mcp"), "ca-leaf".into(), opts).await;
    let _login = login.expect("OAuth discovery must trust self-signed CA:TRUE leaf via tls.ca_bundle");

    // 2. MCP transport `http_client` trusts the same self-signed CA:TRUE leaf via tls.ca_bundle.
    let spec = crate::mcp::conn::Spec::parse(serde_json::json!({
        "name": "ca-leaf",
        "url": format!("https://127.0.0.1:{port}/mcp"),
        "tls": { "ca_bundle": ca }
    }))
    .unwrap();
    let client = crate::mcp::conn_transport::http_client(&spec).await.unwrap();
    let resp = client.get(format!("https://127.0.0.1:{port}/health")).send().await;
    server.abort();
    let resp = resp.expect("MCP http_client must trust self-signed CA:TRUE leaf via tls.ca_bundle");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn oauth_login_cancel_aborts_finish_and_releases_callback_port_immediately() {
    let (port, server) = https_oauth_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let cb_port = probe.local_addr().unwrap().port();
    drop(probe);

    let opts = OAuthOpts {
        client_id: Some("pre-client".into()),
        callback_port: Some(cb_port),
        ca_bundle: Some(ca),
        ..Default::default()
    };

    // 1. Cancel before finish(): releases the listener synchronously and finish() reports cancelled.
    let login1 = begin(format!("https://127.0.0.1:{port}/mcp"), "cancel-pre".into(), opts.clone()).await.unwrap();
    assert!(std::net::TcpListener::bind(("127.0.0.1", cb_port)).is_err(), "port must be bound while pending");
    login1.cancel();
    assert!(
        std::net::TcpListener::bind(("127.0.0.1", cb_port)).is_ok(),
        "cancel() before finish() must release callback_port immediately"
    );
    let err1 = login1.finish(Duration::from_secs(60)).await.unwrap_err();
    assert!(err1.contains("cancelled"), "{err1}");

    // 2. Cancel while finish() is awaiting: aborts the wait and frees callback_port for immediate rebind.
    let login2 =
        Arc::new(begin(format!("https://127.0.0.1:{port}/mcp"), "cancel-mid".into(), opts.clone()).await.unwrap());
    let login2_wait = Arc::clone(&login2);
    let wait_task = tokio::spawn(async move { login2_wait.finish(Duration::from_secs(300)).await });
    tokio::task::yield_now().await;
    login2.cancel();
    let err2 = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("finish() must abort promptly on cancel()")
        .unwrap()
        .unwrap_err();
    assert!(err2.contains("cancelled"), "{err2}");
    // Idempotent repeat cancel and immediate reuse of the same fixed callback_port.
    login2.cancel();
    let login3 = begin(format!("https://127.0.0.1:{port}/mcp"), "cancel-rebind".into(), opts).await.unwrap();
    login3.cancel();
    server.abort();
}

#[tokio::test]
async fn oauth_login_save_with_gate_respects_cancel_and_waits_for_in_flight_save() {
    let dir = tempfile::tempdir().unwrap();
    let cred_path = dir.path().join("creds.json");
    let store = FileCredentialStore(cred_path.clone());
    let creds = serde_json::from_value::<StoredCredentials>(serde_json::json!({
        "client_id": "test-client",
        "token_response": { "access_token": "tok", "token_type": "bearer" }
    }))
    .unwrap();

    // 1. Pre-cancelled LoginSaveGate refuses to write credentials to disk.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let gate = LoginSaveGate { cancel, in_flight_save: Arc::new(Mutex::new(())) };
    let err = store.save_with_gate(creds, Some(&gate)).await.unwrap_err();
    assert!(err.to_string().contains("cancelled"), "{err}");
    assert!(!cred_path.exists(), "cancelled login save must not create credential file");

    // 2. OAuthLogin::finish awaits in_flight_save before returning cancelled.
    let (port, server) = https_oauth_fixture().await;
    let ca = write_test_ca(&dir);
    let opts = OAuthOpts { client_id: Some("pre-client".into()), ca_bundle: Some(ca), ..Default::default() };
    let login = Arc::new(begin(format!("https://127.0.0.1:{port}/mcp"), "cancel-save".into(), opts).await.unwrap());
    let save_guard = login.in_flight_save.clone().lock_owned().await;
    let login_wait = Arc::clone(&login);
    let mut wait_task = tokio::spawn(async move { login_wait.finish(Duration::from_secs(60)).await });
    tokio::task::yield_now().await;
    login.cancel();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut wait_task).await.is_err(),
        "finish() must wait for an in-flight save to settle before returning cancelled"
    );
    drop(save_guard);
    let err2 = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("finish() must return once in-flight save settles")
        .unwrap()
        .unwrap_err();
    assert!(err2.contains("cancelled"), "{err2}");
    server.abort();
}

#[tokio::test]
async fn oauth_login_external_abort_during_save_enforces_settled_boundary() {
    let (port, server) = https_oauth_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let ca = write_test_ca(&dir);
    let server_url = format!("https://127.0.0.1:{port}/mcp");
    let key = format!("abort-real-save-{port}");
    let opts = OAuthOpts { client_id: Some("ca-client".into()), ca_bundle: Some(ca), ..Default::default() };
    let login = Arc::new(begin(server_url, key, opts).await.unwrap());
    let cred_path = login.cred_path.clone();
    let _ = std::fs::remove_file(&cred_path);

    // 1. Drive the real `OAuthLogin::finish()` -> production `save_with_gate()` path and
    //    externally abort `finish()` mid-`spawn_blocking` save.
    let (save_entered_rx, save_release_tx) = install_test_blocking_pause(&cred_path, "save");
    let state = url_state_param(&login.url).expect("authorization URL must carry state");
    login.paste(format!("{}?code=code-ca&state={state}", login.redirect));

    let login_wait = Arc::clone(&login);
    let wait_task = tokio::spawn(async move { login_wait.finish(Duration::from_secs(10)).await });
    tokio::time::timeout(Duration::from_secs(5), save_entered_rx)
        .await
        .expect("finish() must reach production save_with_gate() spawn_blocking")
        .unwrap();

    wait_task.abort();
    let _ = wait_task.await;

    let login_idle = Arc::clone(&login);
    let mut idle_task = tokio::spawn(async move { login_idle.wait_save_idle().await });
    let store = FileCredentialStore(cred_path.clone());
    let mut clear_task = tokio::spawn(async move { store.clear().await });

    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut idle_task).await.is_err(),
        "wait_save_idle() must block while aborted finish()'s spawn_blocking write is active"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut clear_task).await.is_err(),
        "FileCredentialStore::clear() must wait for active spawn_blocking write to settle"
    );

    save_release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), idle_task).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(2), clear_task).await.unwrap().unwrap().unwrap();
    assert!(!cred_path.exists(), "clear() must run after blocking write finishes so no stale file remains");

    // 2. Externally abort `FileCredentialStore::clear()` mid-`spawn_blocking` and verify the path
    //    lock remains held until `std::fs::remove_file` completes.
    let store = FileCredentialStore(cred_path.clone());
    store.save_bearer("tok-clear").await.unwrap();
    assert!(cred_path.exists());

    let (clear_entered_rx, clear_release_tx) = install_test_blocking_pause(&cred_path, "clear");
    let store_clear = FileCredentialStore(cred_path.clone());
    let clear_task2 = tokio::spawn(async move { store_clear.clear().await });
    tokio::time::timeout(Duration::from_secs(2), clear_entered_rx)
        .await
        .expect("clear() must enter spawn_blocking")
        .unwrap();

    clear_task2.abort();
    let _ = clear_task2.await;

    let login_idle2 = Arc::clone(&login);
    let mut idle_task2 = tokio::spawn(async move { login_idle2.wait_save_idle().await });
    let store_load = FileCredentialStore(cred_path.clone());
    let mut load_task = tokio::spawn(async move { store_load.load().await });

    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut idle_task2).await.is_err(),
        "wait_save_idle() must block until aborted clear()'s spawn_blocking finishes"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut load_task).await.is_err(),
        "FileCredentialStore::load() must wait for aborted clear()'s spawn_blocking to settle"
    );

    clear_release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), idle_task2).await.unwrap().unwrap();
    let loaded = tokio::time::timeout(Duration::from_secs(2), load_task).await.unwrap().unwrap().unwrap();
    assert!(loaded.is_none(), "load() after aborted clear()'s spawn_blocking settles must see removed file");

    let _ = std::fs::remove_file(&cred_path);
    let _ = std::fs::remove_file(mare_shared::paths::sibling_lock_path(&cred_path));
    server.abort();
}

#[tokio::test]
async fn concurrent_refresh_and_logout_across_processes_do_not_resurrect_credentials() {
    const CHILD_URL: &str = "MARE_TEST_OAUTH_LOGOUT_RACE_URL";
    if let Ok(url) = std::env::var(CHILD_URL) {
        let mut mgr = auth_manager(&url, "srv-logout-race").await.unwrap();
        let meta: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
            "issuer": url,
            "authorization_endpoint": format!("{url}/authorize"),
            "token_endpoint": format!("{url}/token"),
            "response_types_supported": ["code"]
        }))
        .unwrap();
        mgr.set_metadata(meta);
        assert!(mgr.initialize_from_store().await.unwrap(), "seeded credentials must initialize");
        let _ = mgr.refresh_token().await;
        std::process::exit(0);
    }

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    mare_shared::private::testing::open_to_everyone(dir.path());

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}/mcp");
    let cred_path = {
        let h = sha2::Sha256::digest(base_url.trim_end_matches('/').as_bytes());
        let hex = hex::encode(&h[..8]);
        dir.path().join("state").join("mcp-oauth").join(format!("srv-logout-race-{hex}.json"))
    };
    let seeded: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": "test-client",
        "token_response": {
            "access_token": "acc-1",
            "token_type": "Bearer",
            "expires_in": 1,
            "refresh_token": "rt-1"
        },
        "granted_scopes": [],
        "token_received_at": 0,
        "issuer": base_url
    }))
    .unwrap();
    write_private(&cred_path, &serde_json::to_vec_pretty(&seeded).unwrap()).unwrap();

    let req_seen = Arc::new(tokio::sync::Notify::new());
    let release_req = Arc::new(tokio::sync::Notify::new());
    let srv_seen = req_seen.clone();
    let srv_rel = release_req.clone();
    let srv = tokio::spawn(async move {
        let Ok((mut s, _)) = listener.accept().await else { return };
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = s.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buf[..pos]);
                let content_len = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + content_len {
                    srv_seen.notify_one();
                    srv_rel.notified().await;
                    let body =
                        r#"{"access_token":"acc-2","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-2"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                    break;
                }
            }
        }
    });

    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "mcp::oauth::tests::concurrent_refresh_and_logout_across_processes_do_not_resurrect_credentials",
            "--nocapture",
        ])
        .env(CHILD_URL, &base_url)
        .env("MARE_HOME", dir.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    if tokio::time::timeout(Duration::from_secs(10), req_seen.notified()).await.is_err() {
        let _ = child.kill();
        srv.abort();
        panic!("child refresh process never reached /token");
    }

    // Run production `logout_at` while child refresh holds the refresh critical section
    // waiting on /token: logout must wait for the refresh guard and then remove the credentials.
    let logout_home = dir.path().to_path_buf();
    let logout_url = base_url.clone();
    let logout_task = tokio::spawn(async move {
        let h = sha2::Sha256::digest(logout_url.trim_end_matches('/').as_bytes());
        let hex = hex::encode(&h[..8]);
        let path = logout_home.join("state").join("mcp-oauth").join(format!("srv-logout-race-{hex}.json"));
        logout_at(&path).await.unwrap()
    });

    // Wait briefly so logout reaches the refresh lock while child is still blocked on /token.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!logout_task.is_finished(), "logout must wait for active refresh lock");
    release_req.notify_one();

    let status = tokio::task::spawn_blocking(move || child.wait().unwrap()).await.unwrap();
    assert!(status.success(), "child exited with {status}");
    let had = logout_task.await.unwrap();
    assert!(had, "logout must report and remove the credential file");
    srv.await.unwrap();

    assert!(!cred_path.exists(), "concurrent refresh must not resurrect credentials invalidated by logout");
}

#[tokio::test]
async fn observed_credential_store_refuses_to_resurrect_after_logout_or_overwrite_new_login() {
    let dir = tempfile::tempdir().unwrap();
    let cred_path = dir.path().join("mcp-oauth").join("srv.json");
    let store = FileCredentialStore(cred_path.clone());
    let gen1: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": "test-client",
        "token_response": { "access_token": "acc-1", "token_type": "Bearer", "refresh_token": "rt-1" },
        "granted_scopes": [],
        "token_received_at": 100
    }))
    .unwrap();
    let gen2: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": "test-client",
        "token_response": { "access_token": "acc-2", "token_type": "Bearer", "refresh_token": "rt-2" },
        "granted_scopes": [],
        "token_received_at": 200
    }))
    .unwrap();
    let gen_login: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": "test-client",
        "token_response": { "access_token": "acc-login", "token_type": "Bearer", "refresh_token": "rt-login" },
        "granted_scopes": [],
        "token_received_at": 300
    }))
    .unwrap();

    // 1. Logout deletes the file after ObservedCredentialStore loaded gen1 -> save(gen2) refuses.
    store.save(gen1.clone()).await.unwrap();
    let observed =
        ObservedCredentialStore::new(FileCredentialStore(cred_path.clone()), Arc::new(RefreshObserver::default()));
    assert!(observed.load().await.unwrap().is_some());
    assert!(logout_at(&cred_path).await.unwrap());
    let err = observed.save(gen2.clone()).await.unwrap_err();
    assert!(matches!(err, AuthError::AuthorizationRequired), "expected AuthorizationRequired, got {err:?}");
    assert!(!cred_path.exists(), "refused save must not resurrect logged-out credentials");

    // 2. Logout + re-login replaces disk with gen_login -> stale save(gen2) refuses and preserves gen_login.
    store.save(gen1.clone()).await.unwrap();
    assert!(observed.load().await.unwrap().is_some());
    assert!(logout_at(&cred_path).await.unwrap());
    store.save(gen_login.clone()).await.unwrap();
    let err2 = observed.save(gen2).await.unwrap_err();
    assert!(matches!(err2, AuthError::AuthorizationRequired), "expected AuthorizationRequired, got {err2:?}");
    let kept = store.load().await.unwrap().unwrap();
    assert_eq!(token_generation(&kept), token_generation(&gen_login));
}

#[tokio::test]
async fn cancelled_logout_at_holds_cross_process_refresh_lock_until_blocking_unlink_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let cred_path = dir.path().join("mcp-oauth").join("cancel-logout.json");
    let store = FileCredentialStore(cred_path.clone());
    store.save_bearer("acc-1").await.unwrap();

    let (entered_rx, release_tx) = install_test_blocking_pause(&cred_path, "logout");
    let path_bg = cred_path.clone();
    let handle = tokio::spawn(async move { logout_at(&path_bg).await });

    // Wait until `logout_at` is inside `spawn_blocking`, then abort/drop its async future.
    entered_rx.await.unwrap();
    handle.abort();
    let _ = handle.await;

    // Cross-process lock file (opened independently via OS file handle) AND in-process guard must
    // still be exclusively locked while the orphaned blocking unlink is in flight.
    let sibling_lock = mare_shared::paths::sibling_lock_path(&cred_path);
    let f = std::fs::OpenOptions::new().read(true).write(true).open(&sibling_lock).unwrap();
    assert!(
        matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "OS refresh lock must stay held while cancelled logout_at finishes blocking unlink"
    );
    drop(f);
    assert!(
        store.acquire_refresh_guard_with(Duration::from_millis(40)).await.is_err(),
        "refresh guard contention must remain active until blocking unlink exits"
    );

    // Release the blocking unlink and wait briefly for cleanup; lock must free cleanly.
    let _ = release_tx.send(());
    let reacquired = store.acquire_refresh_guard_with(Duration::from_secs(2)).await;
    assert!(reacquired.is_ok(), "refresh lock should release once blocking unlink finishes");
    assert!(!cred_path.exists());
}

#[tokio::test]
async fn cancelled_save_if_present_and_matching_holds_cross_process_refresh_lock_until_blocking_write_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let cred_path = dir.path().join("mcp-oauth").join("cancel-save.json");
    let store = FileCredentialStore(cred_path.clone());
    let gen1: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": "test-client",
        "token_response": { "access_token": "acc-1", "token_type": "Bearer", "refresh_token": "rt-1" },
        "granted_scopes": [],
        "token_received_at": 100
    }))
    .unwrap();
    let gen2: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": "test-client",
        "token_response": { "access_token": "acc-2", "token_type": "Bearer", "refresh_token": "rt-2" },
        "granted_scopes": [],
        "token_received_at": 200
    }))
    .unwrap();
    store.save(gen1.clone()).await.unwrap();

    let refresh_guard = store.acquire_refresh_guard_with(REFRESH_LOCK_TIMEOUT).await.unwrap();
    let (entered_rx, release_tx) = install_test_blocking_pause(&cred_path, "save_matching");
    let store_bg = FileCredentialStore(cred_path.clone());
    let g1 = gen1.clone();
    let g2 = gen2.clone();
    let save_handle = tokio::spawn(async move { store_bg.save_if_present_and_matching(&g2, Some(&g1)).await });

    // Once blocking write has entered past generation check, drop outer refresh_guard and abort save future.
    entered_rx.await.unwrap();
    drop(refresh_guard);
    save_handle.abort();
    let _ = save_handle.await;

    // Cross-process OS lock and refresh guard must stay held while blocking write proceeds.
    let sibling_lock = mare_shared::paths::sibling_lock_path(&cred_path);
    let f = std::fs::OpenOptions::new().read(true).write(true).open(&sibling_lock).unwrap();
    assert!(
        matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "OS refresh lock must stay held while cancelled save_if_present_and_matching finishes write_private"
    );
    drop(f);
    assert!(
        store.acquire_refresh_guard_with(Duration::from_millis(40)).await.is_err(),
        "concurrent refresh/logout must wait for active blocking write"
    );

    let _ = release_tx.send(());
    let reacquired = store.acquire_refresh_guard_with(Duration::from_secs(2)).await;
    assert!(reacquired.is_ok());
    let stored = store.load().await.unwrap().unwrap();
    assert_eq!(token_generation(&stored), token_generation(&gen2));
}
