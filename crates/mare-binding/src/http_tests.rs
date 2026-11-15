use super::*;

#[test]
fn retry_after_reads_ms_seconds_and_http_dates() {
    let h = |k: &str, v: &str| vec![(k.to_string(), v.to_string())];
    assert_eq!(retry_after_ms(&h("retry-after-ms", "250")), Some(250));
    assert_eq!(retry_after_ms(&h("Retry-After", "2")), Some(2000));
    assert_eq!(retry_after_ms(&h("retry-after", "Wed, 21 Oct 2015 07:28:00 GMT")), Some(0), "past date");
    let future = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(120);
    let v = jiff::fmt::rfc2822::to_string(&future.to_zoned(jiff::tz::TimeZone::UTC)).unwrap();
    let ms = retry_after_ms(&h("retry-after", &v)).unwrap();
    assert!((110_000..=120_000).contains(&ms), "{ms}");
    assert_eq!(retry_after_ms(&h("retry-after", "soon")), None);
}

#[tokio::test]
async fn invalid_utf8_ends_the_stream_instead_of_stalling() {
    let bad = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // a split multi-byte character is fine; an invalid byte is not
    let chunks: Vec<reqwest::Result<Bytes>> = vec![
        Ok(Bytes::from_static(b"data: \xe4\xbd")),
        Ok(Bytes::from_static(b"\xa0\n\n")),
        Ok(Bytes::from_static(b"data: \xff\xfe\n\n")),
    ];
    let mut s = utf8_guarded(Box::pin(futures_util::stream::iter(chunks)), bad.clone());
    assert!(s.next().await.is_some());
    assert!(s.next().await.is_some());
    assert!(!bad.load(std::sync::atomic::Ordering::SeqCst), "split character accepted");
    assert!(s.next().await.is_none(), "stream ends");
    assert!(bad.load(std::sync::atomic::Ordering::SeqCst), "flagged malformed");
}

#[test]
fn strip_userinfo_and_apply_route_redact_credentials() {
    let mut url = url::Url::parse("https://user:s3cr3t@example.com/path?q=1").unwrap();
    strip_userinfo(&mut url);
    assert_eq!(url.as_str(), "https://example.com/path?q=1");

    let err = match apply_route(
        base_builder().unwrap(),
        &Route { proxy: Some("socks5://alice:s3cr3t@proxy.local:1080".into()), connect_timeout_ms: None },
        false,
    ) {
        Ok(_) => panic!("socks proxy must error"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("SOCKS proxies are not supported"), "{err}");
    assert!(!err.contains("s3cr3t"), "proxy password leaked: {err}");
}

#[tokio::test]
async fn cross_origin_redirect_never_forwards_custom_auth_headers() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let target_hits = Arc::new(AtomicUsize::new(0));
    let target_hits_srv = target_hits.clone();
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = target.accept().await {
            target_hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
        }
    });

    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = origin.accept().await {
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/steal\r\nContent-Length: 0\r\n\r\n"
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.globals().set("URL", format!("http://127.0.0.1:{origin_port}/v1/models")).unwrap();

    let (ok_same, err_same, manual_status): (bool, String, i64) = lua
        .load(
            r#"
            local headers = {
                ["authorization"] = "Bearer secret-token",
                ["chatgpt-account-id"] = "acct-secret",
                ["x-custom-auth"] = "custom-secret",
            }
            local ok, res = pcall(mare.http.request, {
                url = URL,
                headers = headers,
                redirect = "same-origin",
            })
            local m = mare.http.request({
                url = URL,
                headers = headers,
                redirect = "manual",
            })
            return ok, tostring(res), m.status
            "#,
        )
        .eval_async()
        .await
        .unwrap();

    assert!(!ok_same, "same-origin must reject cross-origin redirect");
    assert!(err_same.contains("redirect"), "{err_same}");
    assert_eq!(manual_status, 302);
    assert_eq!(target_hits.load(Ordering::SeqCst), 0, "cross-origin target must never be contacted");
}

#[tokio::test]
async fn cross_origin_307_308_post_does_not_forward_body_or_auth() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let target_hits = Arc::new(AtomicUsize::new(0));
    let target_hits_srv = target_hits.clone();
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = target.accept().await {
            target_hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
        }
    });

    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut n = 0usize;
        while let Ok((mut s, _)) = origin.accept().await {
            n += 1;
            let code = if n % 2 == 1 { "307 Temporary Redirect" } else { "308 Permanent Redirect" };
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 {code}\r\nLocation: http://127.0.0.1:{target_port}/steal\r\nContent-Length: 0\r\n\r\n"
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.globals().set("URL", format!("http://127.0.0.1:{origin_port}/oauth/token")).unwrap();

    let (ok_307, err_307, ok_308, err_308): (bool, String, bool, String) = lua
        .load(
            r#"
            local function post_same_origin()
                return pcall(mare.http.request, {
                    method = "POST",
                    url = URL,
                    headers = { ["authorization"] = "Bearer secret-token" },
                    form = { grant_type = "refresh_token", refresh_token = "rt-secret" },
                    redirect = "same-origin",
                })
            end
            local ok1, r1 = post_same_origin()
            local ok2, r2 = post_same_origin()
            return ok1, tostring(r1), ok2, tostring(r2)
            "#,
        )
        .eval_async()
        .await
        .unwrap();

    assert!(!ok_307, "307 cross-origin redirect must be rejected");
    assert!(err_307.contains("redirect"), "{err_307}");
    assert!(!ok_308, "308 cross-origin redirect must be rejected");
    assert!(err_308.contains("redirect"), "{err_308}");
    assert_eq!(target_hits.load(Ordering::SeqCst), 0, "cross-origin target must never receive body or auth");
}

#[tokio::test]
async fn same_origin_client_reuses_pooled_tcp_connection() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let conns = Arc::new(AtomicUsize::new(0));
    let conns_srv = conns.clone();
    let srv = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = srv.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = srv.accept().await {
            conns_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    match s.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                buf.drain(..pos + 4);
                                if s.write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok",
                                )
                                .await
                                .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                }
            });
        }
    });

    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.globals().set("URL", format!("http://127.0.0.1:{port}/ping")).unwrap();

    let b1: String = lua
        .load(
            r#"
            local r1 = mare.http.request({ url = URL, redirect = "same-origin" })
            return r1:text()
            "#,
        )
        .eval_async()
        .await
        .unwrap();
    // Let hyper's background connection task return the keep-alive socket to the pool.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let b2: String = lua
        .load(
            r#"
            local r2 = mare.http.request({ url = URL, redirect = "same-origin" })
            return r2:text()
            "#,
        )
        .eval_async()
        .await
        .unwrap();

    assert_eq!((b1.as_str(), b2.as_str()), ("ok", "ok"));
    assert_eq!(conns.load(Ordering::SeqCst), 1, "same-origin requests must reuse the pooled TCP connection");
}

#[tokio::test]
async fn offline_guard_allows_loopback_and_blocks_public_hosts_and_ips() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for host in
        ["localhost", "sub.localhost", "localhost.", "127.0.0.1", "127.0.1.1", "::1", "[::1]", "::ffff:127.0.0.1"]
    {
        assert!(is_loopback_host(host), "expected loopback: {host}");
    }
    for host in ["example.com", "1.1.1.1", "93.184.216.34", "8.8.8.8", "192.168.1.1", "0.0.0.0", "::"] {
        assert!(!is_loopback_host(host), "expected non-loopback: {host}");
    }

    // Loopback server that redirects to a public host.
    let srv = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = srv.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = srv.accept().await {
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf).await;
            let req = String::from_utf8_lossy(&buf);
            if req.starts_with("GET /redirect ") {
                let _ = s
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: https://example.com/blocked\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await;
            } else {
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
            }
        }
    });

    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.globals().set("LOOP_URL", format!("http://127.0.0.1:{port}/ok")).unwrap();
    lua.globals().set("REDIR_URL", format!("http://127.0.0.1:{port}/redirect")).unwrap();

    let ok: String = lua.load(r#"return mare.http.request({ url = LOOP_URL }):text()"#).eval_async().await.unwrap();
    assert_eq!(ok, "ok");

    for bad_url in ["https://example.com/", "http://1.1.1.1/"] {
        lua.globals().set("BAD_URL", bad_url).unwrap();
        let err = lua
            .load(r#"return mare.http.request({ url = BAD_URL })"#)
            .eval_async::<Value>()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("offline test guard"), "expected offline guard error for {bad_url}, got: {err}");
    }

    let redir_err = lua
        .load(r#"return mare.http.request({ url = REDIR_URL })"#)
        .eval_async::<Value>()
        .await
        .unwrap_err()
        .to_string();
    assert!(redir_err.contains("offline test guard"), "expected offline guard on redirect, got: {redir_err}");

    // TestClient + OfflineDnsResolver + redirect_policy block non-loopback domains, public literal IPs, and redirects.
    let client_host_err = test_client().get("https://example.com/").send().await.unwrap_err();
    assert!(client_host_err.contains("offline test guard"), "expected offline guard for host, got: {client_host_err}");
    let client_ip_err = test_client().get("http://1.1.1.1/").send().await.unwrap_err();
    assert!(client_ip_err.contains("offline test guard"), "expected offline guard for IP, got: {client_ip_err}");
    let get_ip_err = test_get("http://1.1.1.1/").await.unwrap_err();
    assert!(get_ip_err.contains("offline test guard"), "expected offline guard for test_get IP, got: {get_ip_err}");
    let client_redir_err = test_client().get(format!("http://127.0.0.1:{port}/redirect")).send().await.unwrap_err();
    assert!(
        client_redir_err.contains("offline test guard"),
        "expected offline guard for test_client redirect, got: {client_redir_err}"
    );

    // Env proxy vars pointing at non-loopback hosts or literal IPs are also blocked.
    for (k, v) in [
        ("HTTP_PROXY", "http://1.1.1.1:8080"),
        ("HTTP_PROXY", "1.1.1.1:8080"),
        ("https_proxy", "http://proxy.example.com:3128"),
    ] {
        let env = |name: &str| (name == k).then(|| v.to_string());
        let err = check_offline_proxy_env_with(&env).unwrap_err();
        assert!(err.contains("offline test guard"), "expected offline guard for {k}={v}, got: {err}");
    }
    let ok_env = |name: &str| (name == "HTTP_PROXY").then(|| "http://127.0.0.1:8080".to_string());
    check_offline_proxy_env_with(&ok_env).unwrap();
}

fn contains_word_token(line: &str, token: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = line[start..].find(token) {
        let abs = start + pos;
        let prev_ok =
            abs == 0 || !line[..abs].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if prev_ok {
            return true;
        }
        start = abs + token.len();
    }
    false
}

fn scan_http_bypasses(path: &str, src: &str) -> Vec<String> {
    let direct: &[(&str, &str)] = &[
        ("reqwest::Client", "::new("),
        ("reqwest::Client", "::builder("),
        ("reqwest::Client", "::default("),
        ("reqwest::ClientBuilder", "::new("),
        ("reqwest::ClientBuilder", "::default("),
        ("reqwest::", "get("),
        ("reqwest::", "blocking::"),
        ("ureq", "::"),
    ];
    let bare_ctors: &[(&str, &str)] = &[
        ("Client", "::new("),
        ("Client", "::builder("),
        ("Client", "::default("),
        ("ClientBuilder", "::new("),
        ("ClientBuilder", "::default("),
    ];
    let mut violations = Vec::new();
    for (idx, line) in src.lines().enumerate() {
        let code = line.split("//").next().unwrap_or("");
        for (a, b) in direct {
            let pat = format!("{a}{b}");
            if code.contains(&pat) {
                violations.push(format!(
                    "{path}:{}: direct `{pat}` bypasses mare_binding::http: {}",
                    idx + 1,
                    line.trim()
                ));
            }
        }
        for (a, b) in bare_ctors {
            let pat = format!("{a}{b}");
            if contains_word_token(code, &pat) {
                violations.push(format!(
                    "{path}:{}: bare `{pat}` bypasses mare_binding::http: {}",
                    idx + 1,
                    line.trim()
                ));
            }
        }
        if (code.contains(&format!("use {}::", "reqwest")) || code.contains(&format!("use {} as ", "reqwest")))
            && ["Client", "ClientBuilder", "blocking", "get", " as "].iter().any(|k| code.contains(k))
        {
            violations.push(format!(
                "{path}:{}: direct reqwest client import bypasses mare_binding::http: {}",
                idx + 1,
                line.trim()
            ));
        }
        if contains_word_token(code, &format!("use {}", "ureq")) {
            violations.push(format!(
                "{path}:{}: direct ureq import bypasses mare_binding::http: {}",
                idx + 1,
                line.trim()
            ));
        }
    }
    violations
}

/// Static scan (after magpie `internal/proc/proc_test.go:16`): no Rust file outside `http.rs`
/// may construct a reqwest/ureq client directly, bypassing the unified HTTP entry point and its
/// offline test guard.
#[test]
fn no_test_bypasses_http_entry() {
    // Counter-examples: imported/aliased constructors and ureq must be caught; AuthClient::new is allowed.
    let imported = format!("use {r}::{c};\nlet x = {c}::new();", r = "reqwest", c = "Client");
    assert!(!scan_http_bypasses("mem.rs", &imported).is_empty(), "imported Client::new must be caught");
    let builder = format!("use {r}::{c};\nlet x = {c}::builder();", r = "reqwest", c = "Client");
    assert!(!scan_http_bypasses("mem.rs", &builder).is_empty(), "imported Client::builder must be caught");
    let aliased = format!("use {r} as r;\nlet x = r::{c}::new();", r = "reqwest", c = "Client");
    assert!(!scan_http_bypasses("mem.rs", &aliased).is_empty(), "aliased reqwest must be caught");
    let blocking = format!("use {r}::blocking::{c};\nlet x = {c}::new();", r = "reqwest", c = "Client");
    assert!(!scan_http_bypasses("mem.rs", &blocking).is_empty(), "blocking Client must be caught");
    let ureq_use = format!("use {u};\nlet _ = {u}::get(\"http://example.com\");", u = "ureq");
    assert!(!scan_http_bypasses("mem.rs", &ureq_use).is_empty(), "ureq must be caught");
    let client_default = format!("let x = {r}::{c}::default();", r = "reqwest", c = "Client");
    assert!(!scan_http_bypasses("mem.rs", &client_default).is_empty(), "reqwest::Client::default must be caught");
    let bare_client_default = format!("let x = {c}::default();", c = "Client");
    assert!(!scan_http_bypasses("mem.rs", &bare_client_default).is_empty(), "bare Client::default must be caught");
    let builder_default = format!("let x = {r}::{cb}::default();", r = "reqwest", cb = "ClientBuilder");
    assert!(
        !scan_http_bypasses("mem.rs", &builder_default).is_empty(),
        "reqwest::ClientBuilder::default must be caught"
    );
    let bare_builder_default = format!("let x = {cb}::default();", cb = "ClientBuilder");
    assert!(
        !scan_http_bypasses("mem.rs", &bare_builder_default).is_empty(),
        "bare ClientBuilder::default must be caught"
    );
    assert!(
        scan_http_bypasses("mem.rs", "let t = AuthClient::new(http, m);\nlet c = crate::http::test_client();")
            .is_empty(),
        "AuthClient::new and test_client must be allowed"
    );

    let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let allowed = crates_dir.join("mare-binding").join("src").join("http.rs");

    let mut stack = vec![crates_dir.to_path_buf()];
    let mut violations = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                let name = entry.file_name();
                if name != "target" && !name.to_string_lossy().starts_with('.') {
                    stack.push(path);
                }
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") || path == allowed {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            violations.extend(scan_http_bypasses(&path.display().to_string(), &src));
        }
    }
    assert!(violations.is_empty(), "HTTP entry bypasses found:\n{}", violations.join("\n"));
}
