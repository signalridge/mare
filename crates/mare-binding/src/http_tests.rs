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
        reqwest::Client::builder(),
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
