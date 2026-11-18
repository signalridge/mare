//! `mare.net.unix` (client and server) and the public `ui/wait-start` / `ui/wait-end` events.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;

use crate::common::*;

/// Fake line server: echoes each line as {"ok":<line>}; lines containing "silent" get no answer.
fn echo_server(sock: &std::path::Path) {
    let listener = UnixListener::bind(sock).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut w = stream.try_clone().unwrap();
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    if !line.contains("silent") {
                        let _ = writeln!(w, "{{\"ok\":{line}}}");
                    }
                }
            });
        }
    });
}

#[tokio::test]
async fn unix_client_requests_persists_times_out_and_reports_errors() {
    local(async {
        let env = TestEnv::new().await;
        let sock = env.home.path().join("s.sock");
        echo_server(&sock);
        let h = env.host().no_session().build().await;
        global(&h, "SOCK", sock.to_string_lossy().to_string());
        let (one, a, b, timeout_err, missing_err): (String, String, String, String, String) = eval(
            &h,
            r#"
            local u = mare.net.unix
            local one = u.request(SOCK, '{"id":1}', { timeout_ms = 1000 })
            local c = assert(u.connect(SOCK, { timeout_ms = 1000 }))
            assert(c:write_line('{"id":2}'))
            local a = c:read_line({ timeout_ms = 1000 })
            assert(c:write_line('{"id":3}\n'))
            local b = c:read_line({ timeout_ms = 1000 })
            c:close()
            local r, terr = u.request(SOCK, '{"method":"silent"}', { timeout_ms = 200 })
            assert(r == nil)
            local _, merr = u.connect(SOCK .. ".missing", { timeout_ms = 200 })
            return one, a, b, terr, merr
        "#,
        )
        .await;
        assert_eq!(one, r#"{"ok":{"id":1}}"#);
        assert_eq!((a.as_str(), b.as_str()), (r#"{"ok":{"id":2}}"#, r#"{"ok":{"id":3}}"#));
        assert_eq!(timeout_err, "timeout");
        assert!(!missing_err.is_empty());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unix_listen_serves_concurrent_clients_with_0600_and_unlinks_on_close() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let lsock = env.home.path().join("peers/l.sock");
        global(&h, "LSOCK", lsock.to_string_lossy().to_string());
        let (r1, r2, busy): (String, String, bool) = eval(
            &h,
            r#"
            local u = mare.net.unix
            SRV = assert(u.listen(LSOCK, function(conn)
                local line = conn:read_line()
                conn:write_line("echo:" .. line)
                conn:close()
            end))
            local c1, c2 = assert(u.connect(LSOCK)), assert(u.connect(LSOCK))
            c2:write_line("b"); c1:write_line("a")
            local r1, r2 = c1:read_line(), c2:read_line()
            return r1, r2, u.listen(LSOCK, function() end) == nil   -- live socket: refused
        "#,
        )
        .await;
        assert_eq!((r1.as_str(), r2.as_str(), busy), ("echo:a", "echo:b", true));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&lsock).unwrap().permissions().mode() & 0o777, 0o600);
        exec(&h, "SRV:close()").await;
        assert!(!lsock.exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn wait_events_wrap_outermost_ui_prompts_including_replacements() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let log: Vec<String> = eval(
            &h,
            r#"
            local log = {}
            C.cordis:on("ui/wait-start", function(e) log[#log + 1] = "start:" .. e.kind .. ":" .. tostring(e.title) end)
            C.cordis:on("ui/wait-end", function(e) log[#log + 1] = "end:" .. e.kind end)
            mare.ui.select = function(opts) return 1 end
            assert(mare.ui.confirm("Push?") == true)           -- confirm → select is one wait
            local saved = mare.ui.input                         -- what a frontend saves before forwarding
            mare.ui.input = function() return "pw" end
            assert(mare.ui.input({ title = "Password" }) == "pw")
            mare.ui.input = saved                               -- restoring must not double-wrap
            mare.ui.input = function() return "x" end
            mare.ui.input({ title = "Again" })
            return log
        "#,
        )
        .await;
        assert_eq!(
            log,
            [
                "start:confirm:Push?",
                "end:confirm",
                "start:input:Password",
                "end:input",
                "start:input:Again",
                "end:input"
            ]
        );
        h.shutdown().await;
    })
    .await
}

/// HTTP server on 127.0.0.1: `/redirect` answers 302 to `location`, anything else 200 "ok";
/// records each request's Host header.
fn http_server(location: String) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::Read;
    let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = srv.local_addr().unwrap().port();
    let hosts = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let seen = hosts.clone();
    std::thread::spawn(move || {
        for mut s in srv.incoming().flatten() {
            let mut b = [0u8; 4096];
            let n = s.read(&mut b).unwrap_or(0);
            let req = String::from_utf8_lossy(&b[..n]).to_string();
            let host = req.lines().find_map(|l| l.strip_prefix("host: ").or(l.strip_prefix("Host: "))).unwrap_or("");
            seen.lock().unwrap().push(host.to_string());
            let resp = if req.starts_with("GET /redirect") {
                format!("HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            } else {
                "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok".to_string()
            };
            let _ = s.write_all(resp.as_bytes());
        }
    });
    (port, hosts)
}

fn fake_dns(names: &[&str]) {
    let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    mare_binding::netauth::set_resolver_override(Some(names.iter().map(|n| (n.to_string(), vec![ip])).collect()));
}

/// `mare.http.request` from inside a tool call with this sandbox `network` table (Lua source).
const IN_TOOL: &str = r#"
    local function in_tool(network, url)
        local ctx = { sandbox = { level = "workspace-write", network = network } }
        local ok, r = mare.exec.run(ctx, function()
            return pcall(function() return mare.http.request({ url = url }):text() end)
        end)
        return ok, tostring(r), ctx.denials and ctx.denials[1] and ctx.denials[1].host or ""
    end
"#;

#[tokio::test]
async fn http_redirects_are_reauthorized_every_hop() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (port, _) = http_server("http://evil.test/steal".into());
        fake_dns(&["good.test", "evil.test"]);
        global(&h, "URL", format!("http://good.test:{port}/redirect"));
        let (ok, err, denied): (bool, String, String) =
            eval(&h, &format!(r#"{IN_TOOL} return in_tool({{ allow = {{ "good.test" }}, allow_local = true }}, URL)"#))
                .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(!ok && err.contains("evil.test") && err.contains("not in the network allow list"), "{err}");
        assert_eq!(denied, "evil.test", "the refused hop is recorded as evidence");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn http_names_resolving_to_private_addresses_are_blocked_and_connections_pinned() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (port, hosts) = http_server(String::new());
        fake_dns(&["rebind.test"]);
        global(&h, "URL", format!("http://rebind.test:{port}/"));
        let (blocked, err, ok, body): (bool, String, bool, String) = eval(
            &h,
            &format!(
                r#"{IN_TOOL}
                   local b, e = in_tool({{ allow = {{ "rebind.test" }} }}, URL)
                   local ok, body = in_tool({{ allow = {{ "rebind.test" }}, allow_local = true }}, URL)
                   return not b, e, ok, body"#
            ),
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(blocked && err.contains("resolves to a local/private address"), "{err}");
        // rebind.test only exists in the authorization layer's resolution: reaching the server
        // proves the connection used the checked address (no second, unchecked lookup)
        assert!(ok && body == "ok", "{body}");
        assert_eq!(hosts.lock().unwrap().as_slice(), [format!("rebind.test:{port}")]);
        h.shutdown().await;
    })
    .await
}

/// One CONNECT through the sandbox proxy (blocking, in a thread): returns the proxy's status line
/// and, on success, what the upstream answered after `inner` was sent through the tunnel.
fn connect_through(proxy: u16, target: &str, inner: &str) -> (String, String) {
    use std::io::Read;
    let mut s = std::net::TcpStream::connect(("127.0.0.1", proxy)).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    write!(s, "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut status = String::new();
    r.read_line(&mut status).unwrap();
    if !status.contains(" 200 ") {
        return (status, String::new());
    }
    loop {
        let mut l = String::new();
        if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
            break;
        }
    }
    s.write_all(inner.as_bytes()).unwrap();
    let mut body = String::new();
    let _ = r.read_to_string(&mut body);
    (status, body)
}

#[tokio::test]
async fn proxy_guarantees_cover_the_connect_target_not_names_inside_the_tunnel() {
    // SPEC §3.6 part two.5: guaranteed — the CONNECT target is in the rules, its resolved addresses
    // aren't local/private (unless allow_local), and the connection goes to the checked address.
    // Not guaranteed — the application-level name inside a pass-through tunnel (no SNI inspection;
    // Codex network-proxy and Cursor don't either). Shared IP: rules are by name, not address.
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (port, hosts) = http_server(String::new());
        fake_dns(&["allowed.test", "other.test"]); // both names share 127.0.0.1
        let policy_of = |src: &str| -> mare_binding::netauth::NetPolicy {
            let lua = mlua::Lua::new();
            let t: mlua::Table = lua.load(src).eval().unwrap();
            mare_binding::netauth::NetPolicy::from_lua(&t).unwrap()
        };
        let local_ok = mare_binding::netproxy::ProxyHandle::start(policy_of(
            r#"return { allow = { "allowed.test" }, allow_local = true }"#,
        ))
        .unwrap();
        let strict =
            mare_binding::netproxy::ProxyHandle::start(policy_of(r#"return { allow = { "allowed.test" } }"#)).unwrap();
        let (p1, p2) = (local_ok.port(), strict.port());
        let res = tokio::task::spawn_blocking(move || {
            let inner = "GET / HTTP/1.1\r\nHost: other.test\r\nConnection: close\r\n\r\n";
            (
                // the allowed target passes; the name inside the tunnel isn't checked (documented limit)
                connect_through(p1, &format!("allowed.test:{port}"), inner),
                // same IP, different name: refused — the rule is about the target name
                connect_through(p1, &format!("other.test:{port}"), inner),
                // resolving to a private address without allow_local: refused
                connect_through(p2, &format!("allowed.test:{port}"), inner),
            )
        })
        .await
        .unwrap();
        mare_binding::netauth::set_resolver_override(None);
        let ((s1, b1), (s2, _), (s3, _)) = res;
        assert!(s1.contains(" 200 ") && b1.ends_with("ok"), "allowed target: {s1} {b1}");
        // allowed.test exists only in the proxy's checked resolution: reaching the server proves the
        // tunnel used the checked address; the tunnelled Host header is the unchecked inner name
        assert_eq!(hosts.lock().unwrap().as_slice(), ["other.test"]);
        assert!(s2.contains(" 403 "), "shared IP, other name: {s2}");
        assert!(s3.contains(" 403 "), "private address without allow_local: {s3}");
        let denied = strict.denied();
        assert!(denied.iter().any(|(h, r)| h == "allowed.test" && r.contains("local/private")), "{denied:?}");
        h.shutdown().await;
    })
    .await
}

/// A minimal upstream HTTP proxy: accepts one CONNECT, records its request line, tunnels to
/// 127.0.0.1:<the requested port>.
fn upstream_proxy() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = srv.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for c in srv.incoming() {
            let Ok(mut c) = c else { break };
            let s2 = s2.clone();
            std::thread::spawn(move || {
                let mut head = vec![];
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if c.read(&mut b).unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                let text = String::from_utf8_lossy(&head).into_owned();
                let line = text.lines().next().unwrap_or("").to_string();
                s2.lock().unwrap().push(line.clone());
                let target_port: u16 = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|t| t.rsplit(':').next())
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(0);
                let Ok(mut t) = std::net::TcpStream::connect(("127.0.0.1", target_port)) else { return };
                c.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").unwrap();
                let (mut c2, mut t2) = (c.try_clone().unwrap(), t.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut c2, &mut t2);
                });
                let _ = std::io::copy(&mut t, &mut c);
                let _ = c.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    (port, seen)
}

#[tokio::test]
async fn the_sandbox_proxy_chains_to_an_upstream_proxy() {
    // Codex network-proxy UpstreamClient: behind a corporate proxy, allowed connections go
    // through it (CONNECT by name); refused targets never reach it
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (port, hosts) = http_server(String::new());
        let (up_port, connects) = upstream_proxy();
        fake_dns(&["allowed.test"]);
        let lua = mlua::Lua::new();
        let t: mlua::Table = lua.load(r#"return { allow = { "allowed.test" }, allow_local = true }"#).eval().unwrap();
        let policy = mare_binding::netauth::NetPolicy::from_lua(&t).unwrap();
        let upstream = mare_binding::netproxy::Upstream::fixed(&format!("http://127.0.0.1:{up_port}"), "");
        let proxy = mare_binding::netproxy::ProxyHandle::start_with(policy, None, Some(upstream)).unwrap();
        let p = proxy.port();
        let res = tokio::task::spawn_blocking(move || {
            let inner = "GET / HTTP/1.1\r\nHost: allowed.test\r\nConnection: close\r\n\r\n";
            (
                connect_through(p, &format!("allowed.test:{port}"), inner),
                connect_through(p, &format!("blocked.test:{port}"), inner),
            )
        })
        .await
        .unwrap();
        mare_binding::netauth::set_resolver_override(None);
        let ((s1, b1), (s2, _)) = res;
        assert!(s1.contains(" 200 ") && b1.ends_with("ok"), "through the upstream: {s1} {b1}");
        assert_eq!(connects.lock().unwrap().as_slice(), [format!("CONNECT allowed.test:{port} HTTP/1.1")]);
        assert_eq!(hosts.lock().unwrap().as_slice(), ["allowed.test"]);
        assert!(s2.contains(" 403 "), "refused before the upstream: {s2}");
        drop(proxy);
        h.shutdown().await;
    })
    .await
}

/// A keep-alive origin on 127.0.0.1: answers every request on a connection (closing only after
/// `Connection: close`) and records `<request line> | host=<Host> | connection=<Connection>`.
fn keepalive_server() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = srv.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for c in srv.incoming().flatten() {
            let s2 = s2.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut c = c;
                loop {
                    let mut lines = vec![];
                    loop {
                        let mut l = String::new();
                        if r.read_line(&mut l).unwrap_or(0) == 0 {
                            return;
                        }
                        if l == "\r\n" {
                            break;
                        }
                        lines.push(l.trim_end().to_string());
                    }
                    let get = |k: &str| {
                        lines
                            .iter()
                            .find_map(|l| l.split_once(':').filter(|(n, _)| n.eq_ignore_ascii_case(k)))
                            .map(|(_, v)| v.trim().to_string())
                            .unwrap_or_default()
                    };
                    let (host, conn) = (get("host"), get("connection"));
                    s2.lock().unwrap().push(format!("{} | host={host} | connection={conn}", lines[0]));
                    let _ = c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
                    if conn.eq_ignore_ascii_case("close") {
                        return;
                    }
                }
            });
        }
    });
    (port, seen)
}

/// Raw bytes to the sandbox proxy; everything it answers until it closes (or 5 s pass).
fn raw_through(proxy: u16, req: &str) -> String {
    use std::io::Read;
    let mut s = std::net::TcpStream::connect(("127.0.0.1", proxy)).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    s.write_all(req.as_bytes()).unwrap();
    let mut out = vec![];
    let _ = s.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test]
async fn plain_http_through_the_proxy_checks_the_host_header_and_every_request() {
    // Host-header fronting on a shared IP: the absolute-form URL names an allowed host, but the
    // Host header (what a virtual-hosting origin routes by) names another. The proxy refuses the
    // mismatch and duplicate Host headers, sends the checked authority as Host, and forwards one
    // request per connection (Connection: close), so a second keep-alive request is never sent.
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (port, seen) = keepalive_server();
        fake_dns(&["allowed.test", "other.test"]); // both names share 127.0.0.1
        let lua = mlua::Lua::new();
        let t: mlua::Table = lua.load(r#"return { allow = { "allowed.test" }, allow_local = true }"#).eval().unwrap();
        let policy = mare_binding::netauth::NetPolicy::from_lua(&t).unwrap();
        let proxy = mare_binding::netproxy::ProxyHandle::start_with(policy, None, None).unwrap();
        let p = proxy.port();
        let res = tokio::task::spawn_blocking(move || {
            let a = format!("allowed.test:{port}");
            (
                // allowed, with a keep-alive request: works, and is forwarded with Connection: close
                raw_through(p, &format!("GET http://{a}/ok HTTP/1.1\r\nHost: {a}\r\nConnection: keep-alive\r\n\r\n")),
                // fronting: allowed URL, other Host
                raw_through(p, &format!("GET http://{a}/front HTTP/1.1\r\nHost: other.test:{port}\r\n\r\n")),
                // duplicate Host headers
                raw_through(p, &format!("GET http://{a}/dup HTTP/1.1\r\nHost: {a}\r\nHost: other.test:{port}\r\n\r\n")),
                // pipelined keep-alive: the second request (to a disallowed host) never reaches the origin
                raw_through(
                    p,
                    &format!(
                        "GET http://{a}/first HTTP/1.1\r\nHost: {a}\r\nConnection: keep-alive\r\n\r\n\
                         GET http://other.test:{port}/second HTTP/1.1\r\nHost: other.test:{port}\r\n\r\n"
                    ),
                ),
                // origin-form with a disallowed Host
                raw_through(p, &format!("GET /origin HTTP/1.1\r\nHost: other.test:{port}\r\n\r\n")),
            )
        })
        .await
        .unwrap();
        mare_binding::netauth::set_resolver_override(None);
        let (ok, front, dup, pipelined, origin) = res;
        assert!(ok.starts_with("HTTP/1.1 200 ") && ok.ends_with("ok"), "allowed: {ok}");
        assert!(front.starts_with("HTTP/1.1 403 ") && front.contains("does not match"), "fronting: {front}");
        assert!(dup.starts_with("HTTP/1.1 400 ") && dup.contains("more than one Host"), "duplicate Host: {dup}");
        assert!(pipelined.starts_with("HTTP/1.1 200 ") && pipelined.matches("HTTP/1.1").count() == 1, "{pipelined}");
        assert!(origin.starts_with("HTTP/1.1 403 "), "origin-form, disallowed Host: {origin}");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                format!("GET /ok HTTP/1.1 | host=allowed.test:{port} | connection=close"),
                format!("GET /first HTTP/1.1 | host=allowed.test:{port} | connection=close"),
            ]
        );
        let denied = proxy.denied();
        assert!(denied.iter().any(|(h, r)| h.starts_with("other.test") && r.contains("does not match")), "{denied:?}");
        assert!(denied.iter().any(|(h, r)| h == "other.test" && r.contains("allow list")), "{denied:?}");
        drop(proxy);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn http_redirect_policy_and_final_url_are_public() {
    local(async {
        let env = TestEnv::new().await;
        let (target, hits) = http_server("/plain".into());
        let (port, _) = http_server(format!("http://127.0.0.1:{target}/plain"));
        let (cred_port, _) = http_server(format!("http://other:secret@127.0.0.1:{target}/plain"));
        let h = env.host().no_session().build().await;
        global(&h, "URL", format!("http://127.0.0.1:{port}/redirect"));
        global(&h, "CRED_URL", format!("http://user:pass@127.0.0.1:{cred_port}/redirect"));
        let (status, manual_url, final_url, cred_final_url, blocked, zero): (u16, String, String, String, String, String) =
            eval(
                &h,
                r#"
            local r = mare.http.request({ url = URL, redirect = "manual" })
            local status, url = r.status, r.url
            r:close()
            local f = mare.http.request({ url = URL })
            local final = f.url
            assert(f:text() == "ok")
            local cf = mare.http.request({ url = CRED_URL })
            local cred_final = cf.url
            assert(cf:text() == "ok")
            local ok, err = pcall(function() mare.http.request({ url = URL, redirect = "same-origin" }) end)
            assert(not ok)
            local ok2, err2 = pcall(function() mare.http.request({ url = URL, max_redirects = 0 }) end)
            assert(not ok2)
            return status, url, final, cred_final, tostring(err), tostring(err2)
        "#,
            )
            .await;
        assert_eq!(status, 302);
        assert_eq!(manual_url, format!("http://127.0.0.1:{port}/redirect"));
        assert_eq!(final_url, format!("http://127.0.0.1:{target}/plain"));
        assert_eq!(cred_final_url, format!("http://127.0.0.1:{target}/plain"));
        assert!(blocked.contains("redirect"), "{blocked}");
        assert!(zero.contains("redirect"), "{zero}");
        assert_eq!(hits.lock().unwrap().len(), 2);

        // Restricted network (send_authorized) also enforces redirect="manual", "same-origin", max_redirects, and userinfo stripping.
        fake_dns(&["good.test", "other.test"]);
        let (same_port, _) = http_server(format!("http://other.test:{target}/plain"));
        global(&h, "AUTH_URL", format!("http://user:pw@good.test:{same_port}/redirect"));
        let (ok_man, man_status, man_url, ok_same, same_err, ok_zero, zero_err, ok_follow, follow_url): (
            bool,
            u16,
            String,
            bool,
            String,
            bool,
            String,
            bool,
            String,
        ) = eval(
            &h,
            r#"
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "good.test", "other.test" }, allow_local = true } } }
            return mare.exec.run(ctx, function()
                local r = mare.http.request({ url = AUTH_URL, redirect = "manual" })
                local ms, mu = r.status, r.url
                r:close()
                local ok1, e1 = pcall(function() mare.http.request({ url = AUTH_URL, redirect = "same-origin" }) end)
                local ok2, e2 = pcall(function() mare.http.request({ url = AUTH_URL, max_redirects = 0 }) end)
                local f = mare.http.request({ url = AUTH_URL })
                local fu = f.url
                assert(f:text() == "ok")
                return true, ms, mu, ok1, tostring(e1), ok2, tostring(e2), true, fu
            end)
        "#,
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(ok_man && man_status == 302 && man_url == format!("http://good.test:{same_port}/redirect"), "{man_url}");
        assert!(!ok_same && same_err.contains("cross-origin"), "{same_err}");
        assert!(!ok_zero && zero_err.contains("too many redirects"), "{zero_err}");
        assert!(ok_follow && follow_url == format!("http://other.test:{target}/plain"), "{follow_url}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn integration_tests_block_non_loopback_http_by_default() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (ok, err): (bool, String) = eval(
            &h,
            r#"
            local ok, e = pcall(function() return mare.http.request({ url = "https://example.com/" }) end)
            return ok, tostring(e)
            "#,
        )
        .await;
        assert!(!ok && err.contains("offline test guard"), "in-process host must block public HTTP: {err}");
        h.shutdown().await;

        // Child `mare` binary spawned by integration tests receives MARE_TEST_OFFLINE=1 via mare_cmd().
        let (loop_port, _) = http_server(String::new());
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                r#"
            local ok, e = pcall(function() return mare.http.request({{ url = "http://1.1.1.1/" }}) end)
            assert(not ok and tostring(e):find("offline test guard", 1, true), "expected offline guard, got: " .. tostring(e))
            local r = mare.http.request({{ url = "http://127.0.0.1:{loop_port}/ok" }})
            assert(r:text() == "ok", "loopback HTTP must remain allowed")
            print("NET_OK")
            os.exit(0)
            "#
            ),
        )
        .unwrap();
        let out = mare_cmd()
            .args(["-p", "--model", "faux/echo", "--no-session", "--yolo", "hi"])
            .current_dir(&env.cwd)
            .env("MARE_HOME", env.home.path())
            .env("HOME", env.home.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "mare_bin failed: {}", String::from_utf8_lossy(&out.stderr));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("NET_OK"),
            "init.lua did not complete: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    })
    .await
}

/// Only `tests/common` names the `mare` binary (Fable batch 4 #3 / R10-c). `mare_bin()` is private
/// there, so the compiler rejects any other way to start `mare` without the offline guard; this
/// check closes the one remaining door, writing the binary path out by hand. The literal can't be
/// aliased, so a plain substring search is complete (no Rust lexing).
#[test]
fn only_tests_common_names_the_mare_binary() {
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    // tests/common is one module split by responsibility (common-mod-split): any of its files may name the binary
    let common = tests.join("common");
    // spelled in two halves so this file doesn't match itself
    let needle = format!("{}{}", "CARGO_BIN_EXE_", "mare\"");
    let mut stack = vec![tests];
    let mut violations = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") && !path.starts_with(&common) {
                let src = std::fs::read_to_string(&path).unwrap();
                if src.contains(&needle) {
                    violations.push(path.display().to_string());
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "start mare through tests/common (mare_cmd and friends), not by path: {violations:?}"
    );
}

#[tokio::test]
async fn allow_live_overrides_offline_guard_via_mock_proxy() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    local(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = "from-mock-proxy";
                let resp =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            local ok, r = pcall(function() return mare.http.request({ url = "http://example.com/" }) end)
            if not ok then
                print("ERR:" .. tostring(r))
                os.exit(2)
            end
            print("BODY:" .. r:text())
            os.exit(0)
            "#,
        )
        .unwrap();

        // 1. Isolated child with MARE_TEST_OFFLINE=1 and NO MARE_TEST_ALLOW_LIVE:
        //    must reject http://example.com/ and never touch the mock proxy.
        let mut cmd_offline = mare_cmd();
        cmd_offline
            .args(["-p", "--model", "faux/echo", "--no-session", "--yolo", "hi"])
            .current_dir(&env.cwd)
            .env("MARE_HOME", env.home.path())
            .env("HOME", env.home.path())
            .env("MARE_TEST_OFFLINE", "1")
            .env_remove("MARE_TEST_ALLOW_LIVE")
            .env("HTTP_PROXY", format!("http://127.0.0.1:{proxy_port}"))
            .env_remove("NO_PROXY")
            .env_remove("no_proxy");
        let out_offline = tokio::task::spawn_blocking(move || cmd_offline.output().unwrap()).await.unwrap();
        let out_offline_text =
            format!("{}{}", String::from_utf8_lossy(&out_offline.stdout), String::from_utf8_lossy(&out_offline.stderr));
        assert!(!out_offline.status.success(), "expected offline child to fail: {out_offline_text}");
        assert!(out_offline_text.contains("offline test guard"), "expected offline guard error: {out_offline_text}");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "mock proxy must not be contacted when offline");

        // 2. Same isolated child with MARE_TEST_OFFLINE=1 AND MARE_TEST_ALLOW_LIVE=1:
        //    must bypass the offline guard and hit the local mock proxy.
        let mut cmd_live = mare_cmd();
        cmd_live
            .args(["-p", "--model", "faux/echo", "--no-session", "--yolo", "hi"])
            .current_dir(&env.cwd)
            .env("MARE_HOME", env.home.path())
            .env("HOME", env.home.path())
            .env("MARE_TEST_OFFLINE", "1")
            .env("MARE_TEST_ALLOW_LIVE", "1")
            .env("HTTP_PROXY", format!("http://127.0.0.1:{proxy_port}"))
            .env_remove("NO_PROXY")
            .env_remove("no_proxy");
        let out_live = tokio::task::spawn_blocking(move || cmd_live.output().unwrap()).await.unwrap();
        let out_live_text = String::from_utf8_lossy(&out_live.stdout);
        assert!(
            out_live.status.success(),
            "expected live-opted-in child to succeed, stderr: {}",
            String::from_utf8_lossy(&out_live.stderr)
        );
        assert!(out_live_text.contains("BODY:from-mock-proxy"), "expected proxy response: {out_live_text}");
        assert!(hits.load(Ordering::SeqCst) >= 1, "mock proxy must receive the request when MARE_TEST_ALLOW_LIVE=1");

        srv.abort();
    })
    .await
}

#[tokio::test]
async fn acp_and_pty_children_enforce_offline_guard_by_default() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::Stdio;

    local(async {
        let (loop_port, _) = http_server(String::new());
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let marker = env.home.path().join("offline_ok");
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                r#"
                local ok, e = pcall(function() return mare.http.request({{ url = "http://1.1.1.1/" }}) end)
                assert(not ok and tostring(e):find("offline test guard", 1, true), "expected offline guard, got: " .. tostring(e))
                local r = mare.http.request({{ url = "http://127.0.0.1:{loop_port}/ok" }})
                assert(r:text() == "ok", "loopback HTTP must remain allowed")
                local f = assert(io.open({marker:?}, "w"))
                f:write("ok")
                f:close()
                if os.getenv("MARE_PTY_MARKER") == "1" then
                    print("CHILD_OFFLINE_OK")
                end
                "#,
                marker = marker.to_string_lossy()
            ),
        )
        .unwrap();

        // 1. ACP child launched via mare_cmd()
        let faux_path = env.home.path().join("faux.json");
        std::fs::write(&faux_path, "[]").unwrap();
        let mut acp = mare_cmd()
            .args(["--model", "faux/echo", "acp"])
            .current_dir(&env.cwd)
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &faux_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = acp.stdin.take().unwrap();
        let mut stdout = BufReader::new(acp.stdout.take().unwrap());
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1,"clientCapabilities":{{}}}}}}"#).unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        drop(stdin);
        let status = acp.wait().unwrap();
        assert!(status.success(), "acp child failed: line={line:?}");
        assert!(line.contains(r#""id":1"#), "expected initialize response, got: {line}");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ok");
        std::fs::remove_file(&marker).unwrap();

        // 2. PTY child with MARE_* stripped (matching pty.rs) + explicit MARE_TEST_OFFLINE=1 re-injection
        let mut pty_env: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
            .filter(|(k, _)| k.to_str().is_none_or(|s| !s.starts_with("MARE_") && s != "TERM"))
            .collect();
        pty_env.push(("MARE_HOME".into(), env.home.path().as_os_str().into()));
        pty_env.push(("HOME".into(), env.home.path().as_os_str().into()));
        pty_env.push(("TERM".into(), "xterm-256color".into()));
        pty_env.push(("MARE_NO_TERM_PROBE".into(), "1".into()));
        pty_env.push(("MARE_PTY_MARKER".into(), "1".into()));
        let prog = mare_pty_program(&mut pty_env);
        let args = ["-p", "--model", "faux/echo", "--no-session", "--yolo", "hi"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        let cwd = env.cwd.to_string_lossy().into_owned();
        let (mut term, mut reader, _writer) = mare_binding::platform::Terminal::spawn(
            mare_binding::platform::TerminalCommand {
                prog,
                args: &args,
                cwd: &cwd,
                env: pty_env,
                cols: 100,
                rows: 30,
            },
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if String::from_utf8_lossy(&buf).contains("CHILD_OFFLINE_OK") {
                            break;
                        }
                    }
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
        });
        let output = rx.recv_timeout(std::time::Duration::from_secs(15)).expect("timed out waiting for PTY child");
        let _ = term.try_wait();
        assert!(output.contains("CHILD_OFFLINE_OK"), "PTY child did not pass offline+loopback check: {output}");
    })
    .await
}

/// A minimal local HTTP forward proxy: records the first request line, replies `200 OK` ("ok").
fn recording_http_proxy() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};
    let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = srv.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for c in srv.incoming() {
            let Ok(mut c) = c else { break };
            let s3 = s2.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) > 0 {
                    s3.lock().unwrap().push(line.trim().to_string());
                }
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            });
        }
    });
    (port, seen)
}

#[tokio::test]
async fn fake_ip_local_proxy_uses_hostname_remote_proxy_rejected_and_config_off_disables() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_TEST_ALLOW_LIVE", "1");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"mare.setup({ net = { fake_ip = "auto" } })"#).unwrap();
        let h = env.host().no_session().user_config(false).build().await;
        let (proxy_port, seen_http) = recording_http_proxy();
        let (up_port, seen_connect) = upstream_proxy();
        let (srv_port, _) = http_server(String::new());
        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
            "fake.test".to_string(),
            vec!["198.18.0.5".parse().unwrap(), "fdfe:dcba:9876::1".parse().unwrap()],
        )])));
        global(&h, "LOCAL_PROXY", format!("http://127.0.0.1:{proxy_port}"));
        global(&h, "FAKE_URL", format!("http://fake.test:{srv_port}/hello"));
        let (ok_local, body, ok_remote, remote_err, ok_lit, lit_err): (bool, String, bool, String, bool, String) =
            eval(
                &h,
                r#"
                local ctx_local = { sandbox = { level = "workspace-write", network = { allow = { "fake.test", "198.18.0.5" }, allow_local = true } } }
                local ok1, r1 = mare.exec.run(ctx_local, function()
                    return pcall(function()
                        return mare.http.request({ url = FAKE_URL, proxy = LOCAL_PROXY }):text()
                    end)
                end)
                local ctx = { sandbox = { level = "workspace-write", network = { allow = { "fake.test", "198.18.0.5" } } } }
                local ok2, r2, ok3, r3 = mare.exec.run(ctx, function()
                    local ok2, r2 = pcall(function()
                        return mare.http.request({ url = FAKE_URL, proxy = "http://203.0.113.10:8080" }):text()
                    end)
                    local ok3, r3 = pcall(function()
                        return mare.http.request({ url = "http://198.18.0.5/hello" }):text()
                    end)
                    return ok2, tostring(r2), ok3, tostring(r3)
                end)
                return ok1, tostring(r1), ok2, r2, ok3, r3
            "#,
            )
            .await;
        assert!(ok_local && body == "ok", "local proxy fake-ip failed: {body}");
        assert!(
            seen_http.lock().unwrap().iter().any(|l| l.contains("http://fake.test:") && !l.contains("198.18.0.5")),
            "local proxy must receive hostname, got: {:?}",
            seen_http.lock().unwrap()
        );
        assert!(!ok_remote && remote_err.contains("non-local proxy"), "{remote_err}");
        assert!(!ok_lit && lit_err.contains("local/private"), "{lit_err}");

        // Sandbox proxy: local upstream with allow_local=true + fake_ip=Auto receives hostname;
        // remote upstream with allow_local=false + fake_ip=Auto is refused.
        let mut local_policy = {
            let lua = mlua::Lua::new();
            let t: mlua::Table = lua.load(r#"return { allow = { "fake.test" }, allow_local = true }"#).eval().unwrap();
            mare_binding::netauth::NetPolicy::from_lua(&t).unwrap()
        };
        local_policy.fake_ip = mare_binding::netauth::FakeIpMode::Auto;
        let mut remote_policy = {
            let lua = mlua::Lua::new();
            let t: mlua::Table = lua.load(r#"return { allow = { "fake.test" } }"#).eval().unwrap();
            mare_binding::netauth::NetPolicy::from_lua(&t).unwrap()
        };
        remote_policy.fake_ip = mare_binding::netauth::FakeIpMode::Auto;
        let local_up = mare_binding::netproxy::ProxyHandle::start_with(
            local_policy,
            None,
            Some(mare_binding::netproxy::Upstream::fixed(&format!("http://127.0.0.1:{up_port}"), "")),
        )
        .unwrap();
        let remote_up = mare_binding::netproxy::ProxyHandle::start_with(
            remote_policy,
            None,
            Some(mare_binding::netproxy::Upstream::fixed("http://203.0.113.10:8080", "")),
        )
        .unwrap();
        let (lp, rp) = (local_up.port(), remote_up.port());
        let (s_local, s_remote) = tokio::task::spawn_blocking(move || {
            let inner = "GET / HTTP/1.1\r\nHost: fake.test\r\nConnection: close\r\n\r\n";
            (
                connect_through(lp, &format!("fake.test:{srv_port}"), inner),
                connect_through(rp, &format!("fake.test:{srv_port}"), inner),
            )
        })
        .await
        .unwrap();
        assert!(s_local.0.contains(" 200 "), "local upstream CONNECT: {:?}", s_local);
        assert!(
            seen_connect.lock().unwrap().iter().any(|l| l.contains(&format!("fake.test:{srv_port}"))),
            "upstream must receive hostname: {:?}",
            seen_connect.lock().unwrap()
        );
        assert!(s_remote.0.contains(" 403 "), "remote upstream must be refused: {:?}", s_remote);
        h.shutdown().await;
        drop(local_up);
        drop(remote_up);
        drop(env);

        // Config `net.fake_ip = "off"` disables fake-ip recognition even on direct requests
        let env2 = TestEnv::new().await;
        std::fs::create_dir_all(env2.config_dir()).unwrap();
        std::fs::write(env2.config_dir().join("init.lua"), r#"mare.setup({ net = { fake_ip = "off" } })"#).unwrap();
        let h2 = env2.host().no_session().user_config(false).build().await;
        global(&h2, "FAKE_URL", format!("http://fake.test:{srv_port}/hello"));
        let (warns, ok_off, off_err): (Vec<String>, bool, String) = eval(
            &h2,
            r#"
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "fake.test" } } } }
            local ok, err = mare.exec.run(ctx, function()
                return pcall(function()
                    return mare.http.request({ url = FAKE_URL }):text()
                end)
            end)
            return mare.config_warnings(), ok, tostring(err)
        "#,
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(warns.is_empty(), "unexpected config warnings: {warns:?}");
        assert!(!ok_off && off_err.contains("local/private"), "{off_err}");
        h2.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn default_config_rejects_198_18_0_0_15_and_http_proxy_rejects_unpinned_hostname() {
    local(async {
        let (srv_port, seen_srv) = http_server(String::new());
        let (proxy_port, seen_http) = recording_http_proxy();
        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([
            ("fake.test".to_string(), vec!["198.18.0.5".parse().unwrap()]),
            ("rebind.test".to_string(), vec!["93.184.216.34".parse().unwrap()]),
            ("mixed-fake.test".to_string(), vec!["198.18.0.6".parse().unwrap(), "fd00::1".parse().unwrap()]),
        ])));

        // 1. Default config (net.fake_ip unset -> "off") rejects 198.18.0.0/15 direct request as non-public.
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        global(&h, "FAKE_URL", format!("http://fake.test:{srv_port}/hello"));
        let (ok_def, def_err): (bool, String) = eval(
            &h,
            r#"
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "fake.test" } } } }
            return mare.exec.run(ctx, function()
                local ok1, r1 = pcall(function()
                    return mare.http.request({ url = FAKE_URL }):text()
                end)
                return ok1, tostring(r1)
            end)
        "#,
        )
        .await;
        assert!(!ok_def && def_err.contains("local/private"), "default config must reject 198.18.0.5: {def_err}");
        assert!(
            seen_srv.lock().unwrap().is_empty(),
            "private server must not be reached: {:?}",
            seen_srv.lock().unwrap()
        );
        h.shutdown().await;
        drop(env);

        // 2. Even with net.fake_ip = "auto", explicit proxy with allow_local = false rejects mixed fake-IPv4 + ULA.
        let env2 = TestEnv::new().await;
        std::fs::create_dir_all(env2.config_dir()).unwrap();
        std::fs::write(env2.config_dir().join("init.lua"), r#"mare.setup({ net = { fake_ip = "auto" } })"#).unwrap();
        let h2 = env2.host().no_session().user_config(false).build().await;
        global(&h2, "LOCAL_PROXY", format!("http://127.0.0.1:{proxy_port}"));
        global(&h2, "MIXED_URL", format!("http://mixed-fake.test:{srv_port}/secret"));
        let (ok_mixed, mixed_err): (bool, String) = eval(
            &h2,
            r#"
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "mixed-fake.test" } } } }
            return mare.exec.run(ctx, function()
                local ok, r = pcall(function()
                    return mare.http.request({ url = MIXED_URL, proxy = LOCAL_PROXY }):text()
                end)
                return ok, tostring(r)
            end)
        "#,
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(
            !ok_mixed && mixed_err.contains("allow_local"),
            "explicit proxy must reject mixed fake-IPv4+ULA when allow_local=false: {mixed_err}"
        );
        assert!(seen_http.lock().unwrap().is_empty(), "proxy must not be contacted: {:?}", seen_http.lock().unwrap());
        h2.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn explicit_proxy_with_whitespace_pins_ip_and_allows_authorized_host() {
    local(async {
        let (srv_port, seen_hosts) = http_server(String::new());
        let (up_port, seen_connects) = upstream_proxy();
        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
            "rebind.test".to_string(),
            vec!["93.184.216.34".parse().unwrap()],
        )])));

        let mut env = TestEnv::new().await;
        env.set_var("MARE_TEST_ALLOW_LIVE", "1");
        let h = env.host().no_session().build().await;
        global(&h, "SPACED_PROXY", format!(" http://127.0.0.1:{up_port} "));
        global(&h, "TARGET_URL", format!("http://rebind.test:{srv_port}/hello"));
        let (ok, res): (bool, String) = eval(
            &h,
            r#"
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "rebind.test" } } } }
            return mare.exec.run(ctx, function()
                local ok, r = pcall(function()
                    return mare.http.request({ url = TARGET_URL, proxy = SPACED_PROXY }):text()
                end)
                return ok, tostring(r)
            end)
        "#,
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(
            ok && res == "ok",
            "authorized host via spaced proxy must succeed with pinned CONNECT: ok={ok}, res={res}"
        );
        let connects = seen_connects.lock().unwrap().clone();
        assert_eq!(
            connects,
            vec![format!("CONNECT 93.184.216.34:{srv_port} HTTP/1.1")],
            "upstream proxy must receive pinned IP CONNECT, not hostname: {connects:?}"
        );
        let hosts = seen_hosts.lock().unwrap().clone();
        assert_eq!(
            hosts,
            vec![format!("rebind.test:{srv_port}")],
            "origin server must receive original Host header: {hosts:?}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn pinned_proxy_shim_cleans_up_tasks_and_sockets_on_cancel_and_close() {
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    local(async {
        // (a) Upstream stalls in CONNECT phase; timeout/cancel must close the upstream socket promptly.
        let stalled_eof = Arc::new(Mutex::new(None::<bool>));
        let stalled_eof_srv = stalled_eof.clone();
        let (tx_stalled, rx_stalled) = tokio::sync::oneshot::channel::<()>();
        let stall_srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stall_port = stall_srv.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut c, _)) = stall_srv.accept() else { return };
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if c.read(&mut b).unwrap_or(0) == 0 {
                    break;
                }
                head.push(b[0]);
            }
            c.set_read_timeout(Some(std::time::Duration::from_millis(800))).unwrap();
            let eof = matches!(c.read(&mut b), Ok(0));
            *stalled_eof_srv.lock().unwrap() = Some(eof);
            let _ = tx_stalled.send(());
        });

        // (b) Upstream completes CONNECT and keeps connection open after sending partial chunked body;
        // resp:close() must close the upstream socket promptly while allowing streaming before close().
        let keepopen_res = Arc::new(Mutex::new(None::<String>));
        let keepopen_res_srv = keepopen_res.clone();
        let (tx_keepopen, rx_keepopen) = tokio::sync::oneshot::channel::<()>();
        let keepopen_srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let keepopen_port = keepopen_srv.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut c, _)) = keepopen_srv.accept() else { return };
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if c.read(&mut b).unwrap_or(0) == 0 {
                    return;
                }
                head.push(b[0]);
            }
            c.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").unwrap();
            // Read the inner HTTP request head
            let mut inner = Vec::new();
            while !inner.ends_with(b"\r\n\r\n") {
                if c.read(&mut b).unwrap_or(0) == 0 {
                    return;
                }
                inner.push(b[0]);
            }
            // Send headers + first chunk, then hold the connection open without closing
            c.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n").unwrap();
            c.flush().unwrap();
            c.set_read_timeout(Some(std::time::Duration::from_millis(800))).unwrap();
            let res = format!("{:?}", c.read(&mut b));
            *keepopen_res_srv.lock().unwrap() = Some(res);
            let _ = tx_keepopen.send(());
        });

        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
            "rebind.test".to_string(),
            vec!["93.184.216.34".parse().unwrap()],
        )])));
        let mut env = TestEnv::new().await;
        env.set_var("MARE_TEST_ALLOW_LIVE", "1");
        let h = env.host().no_session().build().await;
        global(&h, "STALL_PROXY", format!("http://127.0.0.1:{stall_port}"));
        global(&h, "KEEPOPEN_PROXY", format!("http://127.0.0.1:{keepopen_port}"));

        let (ok_stall, stall_err, chunk): (bool, String, String) = eval(
            &h,
            r#"
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "rebind.test" } } } }
            return mare.exec.run(ctx, function()
                local ok1, r1 = pcall(function()
                    return mare.http.request({
                        url = "http://rebind.test:8080/stall",
                        proxy = STALL_PROXY,
                        timeout_ms = 120,
                    }):text()
                end)
                local resp = mare.http.request({
                    url = "http://rebind.test:8080/stream",
                    proxy = KEEPOPEN_PROXY,
                })
                local chunk = resp:read()
                resp:close()
                return ok1, tostring(r1), tostring(chunk)
            end)
        "#,
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(!ok_stall, "stalled CONNECT must time out: {stall_err}");
        assert_eq!(chunk, "hello", "streaming chunk must be readable before close()");
        tokio::time::timeout(std::time::Duration::from_secs(2), rx_stalled).await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), rx_keepopen).await.unwrap().unwrap();
        assert_eq!(
            *stalled_eof.lock().unwrap(),
            Some(true),
            "upstream socket stalled in CONNECT must close when request times out/cancels"
        );
        assert_eq!(
            *keepopen_res.lock().unwrap(),
            Some("Ok(0)".to_string()),
            "upstream socket held open after response must close when resp:close() runs"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn allow_local_true_preserves_proxy_basic_auth_for_regular_and_fake_ip_targets() {
    use std::io::{Read, Write};
    local(async {
        let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let srv_port = srv.local_addr().unwrap().port();
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_port = proxy.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in proxy.incoming() {
                let Ok(mut c) = c else { break };
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut b = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if c.read(&mut b).unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(b[0]);
                    }
                    let text = String::from_utf8_lossy(&head);
                    // Base64("user:pass") == "dXNlcjpwYXNz"
                    let has_auth = text
                        .lines()
                        .any(|l| l.to_ascii_lowercase().starts_with("proxy-authorization: basic dxnlcjpwyxnz"));
                    if !has_auth {
                        let _ = c.write_all(
                            b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"test\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        return;
                    }
                    let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
                });
            }
        });
        drop(srv);

        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
            "fake.test".to_string(),
            vec!["198.18.0.5".parse().unwrap()],
        )])));
        let mut env = TestEnv::new().await;
        env.set_var("MARE_TEST_ALLOW_LIVE", "1");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"mare.setup({ net = { fake_ip = "auto" } })"#).unwrap();
        let h = env.host().no_session().user_config(false).build().await;
        global(&h, "AUTH_PROXY", format!("http://user:pass@127.0.0.1:{proxy_port}"));
        global(&h, "REG_URL", format!("http://127.0.0.1:{srv_port}/regular"));
        global(&h, "FAKE_URL", format!("http://fake.test:{srv_port}/fake"));

        let (ok_reg, reg_status, reg_body, ok_fake, fake_status, fake_body): (
            bool,
            i64,
            String,
            bool,
            i64,
            String,
        ) = eval(
            &h,
            r#"
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "127.0.0.1", "fake.test" }, allow_local = true } } }
            return mare.exec.run(ctx, function()
                local r1 = mare.http.request({ url = REG_URL, proxy = AUTH_PROXY })
                local b1 = r1:text()
                local r2 = mare.http.request({ url = FAKE_URL, proxy = AUTH_PROXY })
                local b2 = r2:text()
                return r1.ok, r1.status, b1, r2.ok, r2.status, b2
            end)
        "#,
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(ok_reg && reg_status == 200 && reg_body == "ok", "regular target failed: status={reg_status}, body={reg_body}");
        assert!(ok_fake && fake_status == 200 && fake_body == "ok", "fake-ip target failed: status={fake_status}, body={fake_body}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn allow_local_true_rejects_fake_ip_via_remote_proxy_and_https_proxy_when_strict() {
    local(async {
        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([
            ("fake.test".to_string(), vec!["198.18.0.5".parse().unwrap()]),
            ("rebind.test".to_string(), vec!["93.184.216.34".parse().unwrap()]),
        ])));
        let mut env = TestEnv::new().await;
        env.set_var("MARE_TEST_ALLOW_LIVE", "1");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"mare.setup({ net = { fake_ip = "auto" } })"#).unwrap();
        let h = env.host().no_session().user_config(false).build().await;

        let (ok_http, http_err, ok_https, https_err): (bool, String, bool, String) = eval(
            &h,
            r#"
            local ctx_local = { sandbox = { level = "workspace-write", network = { allow = { "fake.test" }, allow_local = true } } }
            local ok1, r1 = mare.exec.run(ctx_local, function()
                return pcall(function()
                    return mare.http.request({ url = "http://fake.test:8080/hello", proxy = "http://203.0.113.10:8080" }):text()
                end)
            end)
            local ctx_strict = { sandbox = { level = "workspace-write", network = { allow = { "rebind.test" } } } }
            local ok2, r2 = mare.exec.run(ctx_strict, function()
                return pcall(function()
                    return mare.http.request({ url = "http://rebind.test:8080/hello", proxy = "https://127.0.0.1:8443" }):text()
                end)
            end)
            return ok1, tostring(r1), ok2, tostring(r2)
        "#,
        )
        .await;
        assert!(!ok_http && http_err.contains("non-local proxy"), "allow_local=true must reject remote proxy for fake-ip: {http_err}");
        assert!(
            !ok_https && https_err.contains("cannot be pinned when allow_local = false"),
            "https:// proxy must fail closed when allow_local=false: {https_err}"
        );

        let mut remote_policy = {
            let lua = mlua::Lua::new();
            let t: mlua::Table = lua.load(r#"return { allow = { "fake.test" }, allow_local = true }"#).eval().unwrap();
            mare_binding::netauth::NetPolicy::from_lua(&t).unwrap()
        };
        remote_policy.fake_ip = mare_binding::netauth::FakeIpMode::Auto;
        let remote_up = mare_binding::netproxy::ProxyHandle::start_with(
            remote_policy,
            None,
            Some(mare_binding::netproxy::Upstream::fixed("http://203.0.113.10:8080", "")),
        )
        .unwrap();
        let rp = remote_up.port();
        let (status, _) = tokio::task::spawn_blocking(move || {
            connect_through(rp, "fake.test:8080", "GET / HTTP/1.1\r\nHost: fake.test\r\nConnection: close\r\n\r\n")
        })
        .await
        .unwrap();
        mare_binding::netauth::set_resolver_override(None);
        assert!(status.contains(" 403 "), "sandbox proxy with allow_local=true must refuse fake-ip via remote upstream: {status}");
        drop(remote_up);
        h.shutdown().await;
    })
    .await
}

// 参考测试：dsh/Codex/Kimi Code 三家均无同类测试
#[tokio::test]
async fn concurrent_close_unblocks_stalled_read_and_sse() {
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    local(async {
        fn spawn_stalled_proxy(
            response_head: &'static [u8],
        ) -> (u16, Arc<Mutex<Option<String>>>, tokio::sync::oneshot::Receiver<()>) {
            let res = Arc::new(Mutex::new(None::<String>));
            let res_srv = res.clone();
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = srv.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let Ok((mut c, _)) = srv.accept() else { return };
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if c.read(&mut b).unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                c.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").unwrap();
                let mut inner = Vec::new();
                while !inner.ends_with(b"\r\n\r\n") {
                    if c.read(&mut b).unwrap_or(0) == 0 {
                        return;
                    }
                    inner.push(b[0]);
                }
                c.write_all(response_head).unwrap();
                c.flush().unwrap();
                c.set_read_timeout(Some(std::time::Duration::from_millis(800))).unwrap();
                let r = format!("{:?}", c.read(&mut b));
                *res_srv.lock().unwrap() = Some(r);
                let _ = tx.send(());
            });
            (port, res, rx)
        }

        let (read_port, read_eof, rx_read) =
            spawn_stalled_proxy(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
        let (sse_port, sse_eof, rx_sse) =
            spawn_stalled_proxy(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n");

        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
            "rebind.test".to_string(),
            vec!["93.184.216.34".parse().unwrap()],
        )])));
        let mut env = TestEnv::new().await;
        env.set_var("MARE_TEST_ALLOW_LIVE", "1");
        let h = env.host().no_session().build().await;
        global(&h, "READ_PROXY", format!("http://127.0.0.1:{read_port}"));
        global(&h, "SSE_PROXY", format!("http://127.0.0.1:{sse_port}"));

        let (read_close_idx, read_ok, read_err, sse_close_idx, sse_ok, sse_err): (
            i64,
            bool,
            String,
            i64,
            bool,
            String,
        ) = eval(
            &h,
            r#"
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "rebind.test" } } } }
            return mare.exec.run(ctx, function()
                local function check_close(proxy_url, method_name)
                    local resp = mare.http.request({
                        url = "http://rebind.test:8080/stall",
                        proxy = proxy_url,
                    })
                    local ready_tx, ready_rx = mare.task.channel()
                    local done_tx, done_rx = mare.task.channel()
                    mare.task.spawn(function()
                        ready_tx:send(true)
                        local ok, err = pcall(function() return resp[method_name](resp) end)
                        done_tx:send({ ok = ok, err = tostring(err) })
                    end)
                    assert(ready_rx:recv())
                    mare.task.sleep(30)
                    local close_idx = mare.task.select(
                        function() resp:close(); return "closed" end,
                        function() mare.task.sleep(500); return "timeout" end
                    )
                    local res = done_rx:recv()
                    return close_idx, res.ok, res.err
                end

                local c1, ok1, err1 = check_close(READ_PROXY, "read")
                local c2, ok2, err2 = check_close(SSE_PROXY, "next_event")
                return c1, ok1, err1, c2, ok2, err2
            end)
        "#,
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);

        assert_eq!(read_close_idx, 1, "resp:close() must unblock stalled read() without timing out (err={read_err})");
        assert!(
            !read_ok && read_err.contains("aborted"),
            "stalled read() must abort on close: ok={read_ok}, err={read_err}"
        );
        assert_eq!(
            sse_close_idx, 1,
            "resp:close() must unblock stalled next_event() without timing out (err={sse_err})"
        );
        assert!(
            !sse_ok && sse_err.contains("aborted"),
            "stalled next_event() must abort on close: ok={sse_ok}, err={sse_err}"
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), rx_read).await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), rx_sse).await.unwrap().unwrap();
        assert_eq!(
            *read_eof.lock().unwrap(),
            Some("Ok(0)".to_string()),
            "upstream read proxy socket must see EOF after close()"
        );
        assert_eq!(
            *sse_eof.lock().unwrap(),
            Some("Ok(0)".to_string()),
            "upstream SSE proxy socket must see EOF after close()"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn offline_guard_blocks_fake_ip_local_proxy_and_selected_non_loopback_proxy_unless_noproxy() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"mare.setup({ net = { fake_ip = "auto" } })"#).unwrap();
        let (srv_port, _) = http_server(String::new());
        let (proxy_port, seen_http) = recording_http_proxy();
        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
            "fake.test".to_string(),
            vec!["198.18.0.5".parse().unwrap()],
        )])));

        // Set HTTP_PROXY to a non-loopback proxy and NO_PROXY=127.0.0.1 so direct loopback
        // succeeds when NO_PROXY excludes it, while an explicit non-loopback proxy is blocked.
        env.set_var("HTTP_PROXY", "http://203.0.113.10:8080");
        env.set_var("NO_PROXY", "127.0.0.1");

        let h = env.host().no_session().user_config(false).build().await;
        global(&h, "LOCAL_PROXY", format!("http://127.0.0.1:{proxy_port}"));
        global(&h, "FAKE_URL", format!("http://fake.test:{srv_port}/hello"));
        global(&h, "LOOPBACK_URL", format!("http://127.0.0.1:{srv_port}/hello"));
        global(&h, "LOCALHOST_URL", format!("http://localhost:{srv_port}/hello"));

        let (ok_fake, fake_err, ok_remote_proxy, remote_proxy_err, ok_noproxy, noproxy_res): (
            bool,
            String,
            bool,
            String,
            bool,
            String,
        ) = eval(
            &h,
            r#"
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "fake.test", "127.0.0.1", "localhost" }, allow_local = true } } }
            return mare.exec.run(ctx, function()
                local ok1, r1 = pcall(function()
                    return mare.http.request({ url = FAKE_URL, proxy = LOCAL_PROXY }):text()
                end)
                local ok2, r2 = pcall(function()
                    return mare.http.request({ url = LOCALHOST_URL, proxy = "http://203.0.113.10:8080" }):text()
                end)
                local ok3, r3 = pcall(function()
                    return mare.http.request({ url = LOOPBACK_URL }):text()
                end)
                return ok1, tostring(r1), ok2, tostring(r2), ok3, tostring(r3)
            end)
        "#,
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);

        assert!(
            !ok_fake && fake_err.contains("offline test guard"),
            "ViaLocalProxyByName must reject non-loopback target under offline guard: ok={ok_fake}, err={fake_err}"
        );
        assert!(
            seen_http.lock().unwrap().is_empty(),
            "local proxy must not be contacted when offline guard rejects target: {:?}",
            seen_http.lock().unwrap()
        );
        assert!(
            !ok_remote_proxy && remote_proxy_err.contains("offline test guard"),
            "selected non-loopback proxy must be rejected under offline guard: ok={ok_remote_proxy}, err={remote_proxy_err}"
        );
        assert!(
            ok_noproxy && noproxy_res == "ok",
            "NO_PROXY-excluded non-loopback proxy must not block loopback request: ok={ok_noproxy}, res={noproxy_res}"
        );
        h.shutdown().await;
    })
    .await
}
