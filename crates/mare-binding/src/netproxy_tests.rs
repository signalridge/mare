use super::*;

fn fwd(head: &str) -> (String, u16, String, Body) {
    match parse_request(head.as_bytes()) {
        Ok(Request::Forward { host, port, head, body }) => (host, port, String::from_utf8(head).unwrap(), body),
        r => panic!("{r:?}"),
    }
}

#[test]
fn every_request_form_names_one_checked_target() {
    assert_eq!(
        parse_request(b"CONNECT example.com:8443 HTTP/1.1\r\nHost: other\r\n\r\n"),
        Ok(Request::Connect { host: "example.com".into(), port: 8443 })
    );
    // absolute-form: Host rewritten to the URL authority, Connection forced to close, proxy and
    // hop-by-hop headers (and those listed in Connection) dropped
    let (h, p, head, body) =
        fwd("GET http://Example.com/a?b=1 HTTP/1.1\r\nHost: example.com:80\r\nConnection: keep-alive, X-Hop\r\n\
             X-Hop: 1\r\nProxy-Authorization: x\r\nAccept: */*\r\n\r\n");
    assert_eq!((h.as_str(), p, body), ("example.com", 80, Body::None));
    assert_eq!(head, "GET /a?b=1 HTTP/1.1\r\nHost: example.com\r\nAccept: */*\r\nConnection: close\r\n\r\n");
    // no Host header: the URL authority is sent
    let (_, p, head, _) = fwd("GET http://[::1]:8080/ HTTP/1.0\r\n\r\n");
    assert_eq!(p, 8080);
    assert!(head.starts_with("GET / HTTP/1.0\r\nHost: [::1]:8080\r\n"), "{head}");
    // origin-form: the Host header is the target
    let (h, p, _, _) = fwd("GET /x HTTP/1.1\r\nHost: api.test:81\r\n\r\n");
    assert_eq!((h.as_str(), p), ("api.test", 81));
}

#[test]
fn fronting_duplicates_and_smuggling_are_refused() {
    // Host-header fronting: the URL is checked, so the Host must name the same authority
    assert!(matches!(
        parse_request(b"GET http://allowed.test/ HTTP/1.1\r\nHost: evil.test\r\n\r\n"),
        Err(Refusal::Mismatch { .. })
    ));
    assert!(matches!(
        parse_request(b"GET http://allowed.test/ HTTP/1.1\r\nHost: allowed.test:8080\r\n\r\n"),
        Err(Refusal::Mismatch { .. })
    ));
    for bad in [
        "GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\nHost: b.test\r\n\r\n",
        "GET / HTTP/1.1\r\nHost: a.test\r\nhost: b.test\r\n\r\n",
        "GET / HTTP/1.1\r\n\r\n",
        "GET / HTTP/1.1\r\nHost: a.test:bad\r\n\r\n",
        "GET / HTTP/1.1\r\nHost: a.test:0\r\n\r\n",
        "CONNECT a.test:0 HTTP/1.1\r\nHost: a.test:0\r\n\r\n",
        "CONNECT [::1 HTTP/1.1\r\n\r\n",
        "POST http://a.test/ HTTP/1.1\r\nContent-Length: +5\r\n\r\n",
        "POST http://a.test/ HTTP/1.1\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n",
        "POST http://a.test/ HTTP/1.1\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\n",
        "POST http://a.test/ HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
        "GET https://a.test/ HTTP/1.1\r\n\r\n",
        "GET http://a.test/ HTTP/1.1\r\nBad Header\r\n\r\n",
    ] {
        assert!(matches!(parse_request(bad.as_bytes()), Err(Refusal::Bad(_))), "{bad}");
    }
    assert_eq!(fwd("POST http://a.test/ HTTP/1.1\r\nContent-Length: 5\r\n\r\n").3, Body::Length(5));
    assert_eq!(fwd("POST http://a.test/ HTTP/1.1\r\nTransfer-Encoding: Chunked\r\n\r\n").3, Body::Chunked);
}

#[tokio::test]
async fn exactly_one_body_is_forwarded() {
    let mut src = BufReader::new(&b"3\r\nabc\r\n0\r\nX-T: 1\r\n\r\nGET http://evil.test/ HTTP/1.1\r\n\r\n"[..]);
    let mut out = Vec::new();
    forward_body(&mut src, &mut out, &Body::Chunked).await.unwrap();
    assert_eq!(out, b"3\r\nabc\r\n0\r\nX-T: 1\r\n\r\n");
    let mut src = BufReader::new(&b"helloGET / HTTP/1.1\r\n\r\n"[..]);
    let mut out = Vec::new();
    forward_body(&mut src, &mut out, &Body::Length(5)).await.unwrap();
    assert_eq!(out, b"hello");
    let mut src = BufReader::new(&b"hi"[..]);
    assert!(forward_body(&mut src, &mut Vec::new(), &Body::Length(5)).await.is_err());

    // Reject chunk-size u64::MAX + 2 overflow, '+' prefix, and missing CRLF.
    for bad_chunk in [
        &b"ffffffffffffffff\r\n"[..],
        &b"+3\r\nabc\r\n0\r\n\r\n"[..],
        &b"3\r\nabcXX0\r\n\r\n"[..],
        &b"3\nabc\n0\n\n"[..],
    ] {
        let mut src = BufReader::new(bad_chunk);
        assert!(forward_body(&mut src, &mut Vec::new(), &Body::Chunked).await.is_err());
    }
}

#[tokio::test]
async fn fake_ip_http_forward_on_non_80_port_uses_same_http_proxy_for_auth_and_connect() {
    let _guard = crate::netauth::RESOLVER_TEST_LOCK.lock().await;
    crate::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
        "fake.test".to_string(),
        vec!["198.18.0.5".parse().unwrap()],
    )])));

    // Local HTTP_PROXY mock: expects CONNECT fake.test:8443 then GET /hello, replies "via-local".
    let local_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_port = local_listener.local_addr().unwrap().port();
    let seen_connect = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_c = seen_connect.clone();
    let mock_task = tokio::spawn(async move {
        while let Ok((sock, _)) = local_listener.accept().await {
            let seen_c = seen_c.clone();
            tokio::spawn(async move {
                let mut r = BufReader::new(sock);
                let mut line = String::new();
                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                seen_c.lock().unwrap().push(line.trim().to_string());
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let mut sock = r.into_inner();
                let _ = sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                let mut r = BufReader::new(sock);
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let mut sock = r.into_inner();
                let _ =
                    sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nvia-local").await;
            });
        }
    });

    let upstream = Upstream(Arc::new(
        hyper_util::client::proxy::matcher::Matcher::builder()
            .http(format!("http://127.0.0.1:{local_port}"))
            .https("http://remote.invalid:8080".to_string())
            .build(),
    ));
    let mut policy = {
        let lua = mlua::Lua::new();
        let t: mlua::Table = lua.load(r#"return { allow = { "fake.test" }, allow_local = true }"#).eval().unwrap();
        NetPolicy::from_lua(&t).unwrap()
    };
    policy.fake_ip = crate::netauth::FakeIpMode::Auto;
    let proxy = ProxyHandle::start_with(policy, None, Some(upstream.clone())).unwrap();

    // 1. Plain HTTP forward on port 8443: authorized via HTTP_PROXY (local), must connect via HTTP_PROXY (local).
    let mut s = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    s.write_all(b"GET http://fake.test:8443/hello HTTP/1.1\r\nHost: fake.test:8443\r\n\r\n").await.unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).await.unwrap();
    assert!(
        resp.starts_with("HTTP/1.1 200 OK\r\n") && resp.ends_with("via-local"),
        "expected 200 via-local, got: {resp:?}"
    );
    assert!(
        seen_connect.lock().unwrap().iter().any(|l| l == "CONNECT fake.test:8443 HTTP/1.1"),
        "expected CONNECT to local HTTP_PROXY, got: {:?}",
        seen_connect.lock().unwrap()
    );
    assert!(proxy.denied().is_empty(), "unexpected denials: {:?}", proxy.denied());

    // 2. CONNECT on port 8443 with allow_local = false: uses HTTPS_PROXY (remote), so fake-IP must be refused (403).
    let mut strict_policy = {
        let lua = mlua::Lua::new();
        let t: mlua::Table = lua.load(r#"return { allow = { "fake.test" } }"#).eval().unwrap();
        NetPolicy::from_lua(&t).unwrap()
    };
    strict_policy.fake_ip = crate::netauth::FakeIpMode::Auto;
    let strict_proxy = ProxyHandle::start_with(strict_policy, None, Some(upstream)).unwrap();
    let mut s2 = TcpStream::connect(("127.0.0.1", strict_proxy.port())).await.unwrap();
    s2.write_all(b"CONNECT fake.test:8443 HTTP/1.1\r\nHost: fake.test:8443\r\n\r\n").await.unwrap();
    let mut resp2 = String::new();
    s2.read_to_string(&mut resp2).await.unwrap();
    assert!(resp2.starts_with("HTTP/1.1 403 Forbidden\r\n"), "expected 403 for remote HTTPS_PROXY, got: {resp2:?}");

    mock_task.abort();
    drop(strict_proxy);
    drop(proxy);
    crate::netauth::set_resolver_override(None);
}

#[tokio::test]
async fn upstream_proxy_pins_authorized_ip_on_allow_local_false_preventing_dns_rebinding() {
    let _guard = crate::netauth::RESOLVER_TEST_LOCK.lock().await;
    crate::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
        "rebind.test".to_string(),
        vec!["93.184.216.34".parse().unwrap()],
    )])));

    // Private server on 127.0.0.1 representing an internal service reached only via DNS rebinding.
    let priv_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let priv_port = priv_listener.local_addr().unwrap().port();
    let priv_task = tokio::spawn(async move {
        while let Ok((sock, _)) = priv_listener.accept().await {
            tokio::spawn(async move {
                let mut r = BufReader::new(sock);
                let mut line = String::new();
                let _ = r.read_line(&mut line).await;
                let mut sock = r.into_inner();
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\nprivate-secret")
                    .await;
            });
        }
    });

    // Upstream proxy: if given hostname `rebind.test`, rebinds to 127.0.0.1:priv_port; if given pinned IP, refuses.
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_port = up_listener.local_addr().unwrap().port();
    let seen_connect = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_c = seen_connect.clone();
    let up_task = tokio::spawn(async move {
        while let Ok((sock, _)) = up_listener.accept().await {
            let seen_c = seen_c.clone();
            tokio::spawn(async move {
                let mut r = BufReader::new(sock);
                let mut line = String::new();
                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let trimmed = line.trim().to_string();
                seen_c.lock().unwrap().push(trimmed.clone());
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let mut sock = r.into_inner();
                let target = trimmed.split_whitespace().nth(1).unwrap_or("");
                if target.starts_with("rebind.test:") {
                    if let Ok(mut priv_sock) = TcpStream::connect(("127.0.0.1", priv_port)).await {
                        let _ = sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                        let _ = tokio::io::copy_bidirectional(&mut sock, &mut priv_sock).await;
                    }
                } else {
                    let _ = sock.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                }
            });
        }
    });

    let policy = {
        let lua = mlua::Lua::new();
        let t: mlua::Table = lua.load(r#"return { allow = { "rebind.test" } }"#).eval().unwrap();
        NetPolicy::from_lua(&t).unwrap()
    };
    let upstream = Upstream::fixed(&format!("http://127.0.0.1:{up_port}"), "");
    let proxy = ProxyHandle::start_with(policy, None, Some(upstream)).unwrap();

    let mut s = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    let req = format!("GET http://rebind.test:{priv_port}/ HTTP/1.1\r\nHost: rebind.test:{priv_port}\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).await.unwrap();
    assert!(!resp.contains("private-secret"), "upstream proxy must not rebind hostname to private server: {resp:?}");
    assert_eq!(
        seen_connect.lock().unwrap().as_slice(),
        [format!("CONNECT 93.184.216.34:{priv_port} HTTP/1.1")],
        "upstream proxy must receive pinned IP, not hostname"
    );

    priv_task.abort();
    up_task.abort();
    drop(proxy);
    crate::netauth::set_resolver_override(None);
}

#[tokio::test]
async fn local_upstream_proxy_rejects_mixed_fake_ipv4_and_ula_when_allow_local_false() {
    let _guard = crate::netauth::RESOLVER_TEST_LOCK.lock().await;
    crate::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
        "mixed-fake.test".to_string(),
        vec!["198.18.0.5".parse().unwrap(), "fd00::1".parse().unwrap()],
    )])));

    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_port = up_listener.local_addr().unwrap().port();
    let seen_connect = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_c = seen_connect.clone();
    let up_task = tokio::spawn(async move {
        while let Ok((sock, _)) = up_listener.accept().await {
            let seen_c = seen_c.clone();
            tokio::spawn(async move {
                let mut r = BufReader::new(sock);
                let mut line = String::new();
                if r.read_line(&mut line).await.unwrap_or(0) > 0 {
                    seen_c.lock().unwrap().push(line.trim().to_string());
                }
                let mut sock = r.into_inner();
                let _ = sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
            });
        }
    });

    let mut policy = {
        let lua = mlua::Lua::new();
        let t: mlua::Table = lua.load(r#"return { allow = { "mixed-fake.test" } }"#).eval().unwrap();
        NetPolicy::from_lua(&t).unwrap()
    };
    policy.fake_ip = crate::netauth::FakeIpMode::Auto;
    let upstream = Upstream::fixed(&format!("http://127.0.0.1:{up_port}"), "");
    let proxy = ProxyHandle::start_with(policy, None, Some(upstream)).unwrap();

    let mut s = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    s.write_all(b"CONNECT mixed-fake.test:443 HTTP/1.1\r\nHost: mixed-fake.test:443\r\n\r\n").await.unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 403 Forbidden\r\n"), "expected 403 Forbidden, got: {resp:?}");
    assert!(seen_connect.lock().unwrap().is_empty(), "upstream proxy must not be contacted: {:?}", seen_connect);

    up_task.abort();
    drop(proxy);
    crate::netauth::set_resolver_override(None);
}

#[tokio::test]
async fn shared_connect_via_http_proxy_pinned_handles_empty_fallback_auth_ipv6_and_pipelined_bytes() {
    let err = connect_via_http_proxy_pinned("127.0.0.1:1", None, &[]).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_port = up_listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen_c = seen.clone();
    let up_task = tokio::spawn(async move {
        while let Ok((sock, _)) = up_listener.accept().await {
            let seen_c = seen_c.clone();
            tokio::spawn(async move {
                let mut r = BufReader::new(sock);
                let mut line = String::new();
                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut auth_hdr = None;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':')
                        && k.eq_ignore_ascii_case("proxy-authorization")
                    {
                        auth_hdr = Some(v.trim().to_string());
                    }
                }
                let req_line = line.trim().to_string();
                let target = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                seen_c.lock().unwrap().push((req_line, auth_hdr));
                let mut sock = r.into_inner();
                if target == "[::1]:8443" {
                    let _ = sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\npipelined-bytes").await;
                } else {
                    let _ = sock.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                }
            });
        }
    });

    let addrs = vec![
        "203.0.113.10:8443".parse::<std::net::SocketAddr>().unwrap(),
        "[::1]:8443".parse::<std::net::SocketAddr>().unwrap(),
    ];
    let mut up = connect_via_http_proxy_pinned(&format!("127.0.0.1:{up_port}"), Some("Basic dXNlcjpwYXNz"), &addrs)
        .await
        .unwrap();
    let mut buf = [0u8; 15];
    up.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"pipelined-bytes", "CONNECT head reader must not consume tunnel payload");
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [
            ("CONNECT 203.0.113.10:8443 HTTP/1.1".to_string(), Some("Basic dXNlcjpwYXNz".to_string())),
            ("CONNECT [::1]:8443 HTTP/1.1".to_string(), Some("Basic dXNlcjpwYXNz".to_string())),
        ]
    );
    up_task.abort();
}

#[tokio::test]
async fn socks5_handles_ipv4_ipv6_bad_atyp_non_connect_and_denied_targets() {
    async fn socks5_exchange(port: u16, req: &[u8]) -> [u8; 10] {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(&[5, 1, 0]).await.unwrap();
        let mut greeting = [0u8; 2];
        s.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 0]);
        s.write_all(req).await.unwrap();
        let mut reply = [0u8; 10];
        s.read_exact(&mut reply).await.unwrap();
        reply
    }

    let policy = {
        let lua = mlua::Lua::new();
        let t: mlua::Table = lua.load(r#"return { allow = { "only.example" } }"#).eval().unwrap();
        NetPolicy::from_lua(&t).unwrap()
    };
    let proxy = ProxyHandle::start_with(policy, None, None).unwrap();

    // IPv4 target (93.184.216.34:80) -> denied by policy -> REP 0x02 (ruleset).
    let r4 = socks5_exchange(proxy.port(), &[5, 1, 0, 1, 93, 184, 216, 34, 0, 80]).await;
    assert_eq!(r4, [5, 2, 0, 1, 0, 0, 0, 0, 0, 0]);

    // IPv6 target (2001:db8::1:80) -> denied by policy -> REP 0x02 (ruleset).
    let r6 =
        socks5_exchange(proxy.port(), &[5, 1, 0, 4, 0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 80])
            .await;
    assert_eq!(r6, [5, 2, 0, 1, 0, 0, 0, 0, 0, 0]);

    // Unsupported ATYP=9 -> REP 0x08 (address type not supported).
    let r_atyp = socks5_exchange(proxy.port(), &[5, 1, 0, 9]).await;
    assert_eq!(r_atyp, [5, 8, 0, 1, 0, 0, 0, 0, 0, 0]);

    // Non-CONNECT CMD=2 (BIND) with domain ATYP=3 -> REP 0x07 (command not supported).
    let mut bind_req = vec![5, 2, 0, 3, 12];
    bind_req.extend_from_slice(b"only.example");
    bind_req.extend_from_slice(&[0, 80]);
    let r_cmd = socks5_exchange(proxy.port(), &bind_req).await;
    assert_eq!(r_cmd, [5, 7, 0, 1, 0, 0, 0, 0, 0, 0]);

    let denied_hosts: Vec<String> = proxy.denied().into_iter().map(|(h, _)| h).collect();
    assert_eq!(denied_hosts, ["93.184.216.34", "2001:db8::1"]);
}

#[tokio::test]
async fn proxy_start_range_env_and_socks5_tunnel_forward() {
    let policy = {
        let lua = mlua::Lua::new();
        let t: mlua::Table = lua.load(r#"return { allow = { "127.0.0.1" }, allow_local = true }"#).eval().unwrap();
        NetPolicy::from_lua(&t).unwrap()
    };

    // Busy port inside a 1-port range returns AddrInUse; wider range succeeds on the next free port.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy_port = occupied.local_addr().unwrap().port();
    let err = ProxyHandle::start_in(policy.clone(), Some((busy_port, busy_port)))
        .err()
        .expect("single occupied port must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);

    let proxy = if busy_port < u16::MAX - 5 {
        ProxyHandle::start_in(policy, Some((busy_port, busy_port + 5))).unwrap()
    } else {
        ProxyHandle::start(policy).unwrap()
    };
    drop(occupied);

    let env = proxy.env();
    let expected_http = format!("http://127.0.0.1:{}", proxy.port());
    let expected_socks = format!("socks5h://127.0.0.1:{}", proxy.port());
    assert!(env.contains(&("HTTP_PROXY".to_string(), expected_http)));
    assert!(env.contains(&("ALL_PROXY".to_string(), expected_socks)));
    assert!(env.contains(&("NO_PROXY".to_string(), String::new())));

    // Immediate EOF before first byte returns cleanly.
    let eof_sock = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    drop(eof_sock);

    // Live loopback target succeeds over SOCKS5 CONNECT and tunnels bytes.
    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target_listener.local_addr().unwrap().port();
    let target_task = tokio::spawn(async move {
        if let Ok((mut s, _)) = target_listener.accept().await {
            let mut buf = [0u8; 4];
            if s.read_exact(&mut buf).await.is_ok() {
                let _ = s.write_all(&buf).await;
            }
        }
    });

    let mut s = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    s.write_all(&[5, 1, 0]).await.unwrap();
    let mut greeting = [0u8; 2];
    s.read_exact(&mut greeting).await.unwrap();
    assert_eq!(greeting, [5, 0]);
    let [hi, lo] = target_port.to_be_bytes();
    s.write_all(&[5, 1, 0, 1, 127, 0, 0, 1, hi, lo]).await.unwrap();
    let mut reply = [0u8; 10];
    s.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [5, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    s.write_all(b"ping").await.unwrap();
    let mut echoed = [0u8; 4];
    s.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"ping");
    target_task.abort();

    // Closed port triggers REP 0x05 (connection refused).
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let [chi, clo] = closed_port.to_be_bytes();
    let mut s2 = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    s2.write_all(&[5, 1, 0]).await.unwrap();
    s2.read_exact(&mut greeting).await.unwrap();
    s2.write_all(&[5, 1, 0, 1, 127, 0, 0, 1, chi, clo]).await.unwrap();
    s2.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
}

#[tokio::test]
async fn connect_uses_tunnel_upstream_and_forward_uses_http_upstream_regardless_of_port() {
    let _guard = crate::netauth::RESOLVER_TEST_LOCK.lock().await;
    crate::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
        "cross-port.test".to_string(),
        vec!["93.184.216.34".parse().unwrap()],
    )])));

    async fn spawn_mock_upstream(label: &'static str) -> (u16, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_c = seen.clone();
        let task = tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let seen_c = seen_c.clone();
                tokio::spawn(async move {
                    let mut r = BufReader::new(sock);
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    seen_c.lock().unwrap().push(line.trim().to_string());
                    loop {
                        let mut h = String::new();
                        if r.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                            break;
                        }
                    }
                    let mut sock = r.into_inner();
                    let _ = sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                    let mut r = BufReader::new(sock);
                    let mut first = String::new();
                    let _ = r.read_line(&mut first).await;
                    if first.starts_with("GET ") || first.starts_with("POST ") {
                        loop {
                            let mut h = String::new();
                            if r.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                                break;
                            }
                        }
                    }
                    let mut sock = r.into_inner();
                    let body = format!("via-{label}");
                    let resp =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (port, seen, task)
    }

    let (http_port, http_seen, http_task) = spawn_mock_upstream("http").await;
    let (https_port, https_seen, https_task) = spawn_mock_upstream("https").await;

    let upstream = Upstream(Arc::new(
        hyper_util::client::proxy::matcher::Matcher::builder()
            .http(format!("http://127.0.0.1:{http_port}"))
            .https(format!("http://127.0.0.1:{https_port}"))
            .build(),
    ));
    let policy = {
        let lua = mlua::Lua::new();
        let t: mlua::Table = lua.load(r#"return { allow = { "cross-port.test" } }"#).eval().unwrap();
        NetPolicy::from_lua(&t).unwrap()
    };
    let proxy = ProxyHandle::start_with(policy, None, Some(upstream)).unwrap();

    // 1. Plain HTTP absolute-URI request on port 443 must use HTTP_PROXY.
    let mut s_http = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    s_http
        .write_all(b"GET http://cross-port.test:443/hello HTTP/1.1\r\nHost: cross-port.test:443\r\n\r\n")
        .await
        .unwrap();
    let mut resp_http = String::new();
    s_http.read_to_string(&mut resp_http).await.unwrap();
    assert!(resp_http.ends_with("via-http"), "expected response body via-http, got: {resp_http:?}");
    assert_eq!(http_seen.lock().unwrap().len(), 1, "http upstream should receive 1 request");
    assert!(
        https_seen.lock().unwrap().is_empty(),
        "https upstream must receive none: {:?}",
        https_seen.lock().unwrap()
    );

    // 2. HTTP CONNECT tunnel on port 80 must use the tunnel (HTTPS) upstream, not HTTP_PROXY.
    let mut s_connect = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    s_connect.write_all(b"CONNECT cross-port.test:80 HTTP/1.1\r\nHost: cross-port.test:80\r\n\r\n").await.unwrap();
    let mut cr = BufReader::new(s_connect);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        if cr.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    assert!(head.starts_with("HTTP/1.1 200 Connection Established"), "CONNECT failed: {head:?}");
    let mut s_connect = cr.into_inner();
    s_connect.write_all(b"GET /tunnel HTTP/1.1\r\nHost: cross-port.test:80\r\n\r\n").await.unwrap();
    let mut resp_connect = String::new();
    s_connect.read_to_string(&mut resp_connect).await.unwrap();
    assert!(resp_connect.ends_with("via-https"), "expected tunneled response body via-https, got: {resp_connect:?}");
    assert_eq!(http_seen.lock().unwrap().len(), 1, "http upstream must not receive CONNECT:80");
    assert_eq!(https_seen.lock().unwrap().len(), 1, "https upstream should receive CONNECT:80");

    // 3. SOCKS5 CONNECT tunnel on port 80 must also use the tunnel (HTTPS) upstream.
    let mut s_socks = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    s_socks.write_all(&[5, 1, 0]).await.unwrap();
    let mut greeting = [0u8; 2];
    s_socks.read_exact(&mut greeting).await.unwrap();
    assert_eq!(greeting, [5, 0]);
    let target = b"cross-port.test";
    let mut req = vec![5, 1, 0, 3, target.len() as u8];
    req.extend_from_slice(target);
    req.extend_from_slice(&80u16.to_be_bytes());
    s_socks.write_all(&req).await.unwrap();
    let mut reply = [0u8; 10];
    s_socks.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [5, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    s_socks.write_all(b"GET /socks HTTP/1.1\r\nHost: cross-port.test:80\r\n\r\n").await.unwrap();
    let mut resp_socks = String::new();
    s_socks.read_to_string(&mut resp_socks).await.unwrap();
    assert!(resp_socks.ends_with("via-https"), "expected SOCKS5 response body via-https, got: {resp_socks:?}");
    assert_eq!(http_seen.lock().unwrap().len(), 1, "http upstream must not receive SOCKS5:80");
    assert_eq!(https_seen.lock().unwrap().len(), 2, "https upstream should receive SOCKS5:80");

    http_task.abort();
    https_task.abort();
    drop(proxy);
    crate::netauth::set_resolver_override(None);
}

#[tokio::test]
async fn proxy_bounds_concurrency_handshake_timeouts_and_denied_log() {
    let _guard = crate::netauth::RESOLVER_TEST_LOCK.lock().await;
    crate::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
        "allowed.test".to_string(),
        vec!["127.0.0.1".parse().unwrap()],
    )])));

    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    let target_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = target.accept().await {
            let mut r = BufReader::new(&mut sock);
            let mut line = String::new();
            while r.read_line(&mut line).await.unwrap_or(0) > 0 {
                if line == "\r\n" {
                    break;
                }
                line.clear();
            }
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
        }
    });

    let lua = mlua::Lua::new();
    let t: mlua::Table = lua.load(r#"return { allow = { "allowed.test" }, allow_local = true }"#).eval().unwrap();
    let policy = NetPolicy::from_lua(&t).unwrap();
    let proxy = ProxyHandle::start_with_limits(
        policy,
        None,
        None,
        None,
        ProxyLimits { max_clients: 2, handshake_timeout: std::time::Duration::from_millis(80) },
    )
    .unwrap();

    // 1. Occupy both concurrent slots with idle slowloris clients (never send a byte).
    let mut idle1 = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    let idle2 = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // 2. Excess connection beyond max_clients is immediately closed without stalling.
    let mut excess = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    let mut buf = [0u8; 8];
    let excess_res = tokio::time::timeout(std::time::Duration::from_millis(200), excess.read(&mut buf)).await.unwrap();
    assert!(matches!(excess_res, Ok(0) | Err(_)), "excess connection must close cleanly: {excess_res:?}");

    // 3. Initial peek timeout closes idle slowloris slots and frees permits.
    let idle_res = tokio::time::timeout(std::time::Duration::from_millis(300), idle1.read(&mut buf)).await.unwrap();
    assert!(matches!(idle_res, Ok(0) | Err(_)), "idle slowloris slot must time out: {idle_res:?}");
    drop((idle1, idle2));

    // 4. Slow HTTP header client also hits handshake_timeout, not lingering forever.
    let mut partial_http = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    partial_http.write_all(b"CONNECT allowed.test:443 HTTP/1.1\r\n").await.unwrap();
    let hdr_res =
        tokio::time::timeout(std::time::Duration::from_millis(300), partial_http.read(&mut buf)).await.unwrap();
    assert!(matches!(hdr_res, Ok(0) | Err(_)), "partial HTTP header must time out: {hdr_res:?}");

    // 5. After timeouts release slots, a real request succeeds and denials cap at MAX_DENIED_RECORDS.
    let mut ok_sock = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    ok_sock
        .write_all(
            format!("GET http://allowed.test:{target_port}/ HTTP/1.1\r\nHost: allowed.test:{target_port}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut ok_resp = String::new();
    ok_sock.read_to_string(&mut ok_resp).await.unwrap();
    assert!(ok_resp.ends_with("ok"), "{ok_resp:?}");

    assert!(!proxy.has_denied());
    assert_eq!(proxy.first_denied(), None);
    for i in 0..(MAX_DENIED_RECORDS + 10) {
        record(&proxy.denied, &format!("host{i}.invalid"), "blocked");
    }
    assert!(proxy.has_denied());
    assert_eq!(proxy.first_denied(), Some(("host0.invalid".to_string(), "blocked".to_string())));
    assert_eq!(proxy.denied().len(), MAX_DENIED_RECORDS);

    target_task.abort();
    drop(proxy);
    crate::netauth::set_resolver_override(None);
}
