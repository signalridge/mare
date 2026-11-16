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
            C:on("ui/wait-start", function(e) log[#log + 1] = "start:" .. e.kind .. ":" .. tostring(e.title) end)
            C:on("ui/wait-end", function(e) log[#log + 1] = "end:" .. e.kind end)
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

fn strip_rust_comments_for_scan(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    out.push(if bytes[i] == b'\n' { '\n' } else { ' ' });
                    i += 1;
                }
            }
            continue;
        }
        let raw_prefix = if bytes[i] == b'r' {
            Some(1)
        } else if bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'r') {
            Some(2)
        } else {
            None
        };
        if let Some(p) = raw_prefix
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut j = i + p;
            let mut hashes = 0usize;
            while bytes.get(j) == Some(&b'#') {
                hashes += 1;
                j += 1;
            }
            if bytes.get(j) == Some(&b'"') {
                out.push_str(&src[i..=j]);
                i = j + 1;
                while i < bytes.len() {
                    let ch = src[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                    if ch == '"' && bytes.get(i..i + hashes).is_some_and(|s| s.iter().all(|&b| b == b'#')) {
                        out.push('"');
                        for _ in 0..hashes {
                            out.push('#');
                        }
                        i += hashes;
                        break;
                    }
                    out.push(if ch == '\n' { '\n' } else { ' ' });
                }
                continue;
            }
        }
        // Char / byte literal: 'a', '\'', '"', b'"' (do not confuse '"' with string start or 'a lifetime).
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\\') {
                if let Some(rel_end) = bytes[i + 2..].iter().take(12).position(|&b| b == b'\'') {
                    let end = i + 2 + rel_end;
                    out.push_str(&src[i..=end]);
                    i = end + 1;
                    continue;
                }
            } else if bytes.get(i + 1).is_some_and(|&b| b != b'\'' && b != b'\n') && bytes.get(i + 2) == Some(&b'\'') {
                out.push_str(&src[i..=i + 2]);
                i += 3;
                continue;
            }
            out.push('\'');
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            out.push('"');
            i += 1;
            while i < bytes.len() {
                let ch = src[i..].chars().next().unwrap();
                i += ch.len_utf8();
                if ch == '\\' && i < bytes.len() {
                    let esc = src[i..].chars().next().unwrap();
                    out.push(if esc == '\n' { '\n' } else { ' ' });
                    i += esc.len_utf8();
                } else if ch == '"' {
                    out.push('"');
                    break;
                } else {
                    out.push(if ch == '\n' { '\n' } else { ' ' });
                }
            }
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn contains_ident(haystack: &str, ident: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(ident) {
        let abs = start + pos;
        let prev_ok =
            abs == 0 || !haystack[..abs].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let after = abs + ident.len();
        let next_ok = after == haystack.len()
            || !haystack[after..].chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if prev_ok && next_ok {
            return true;
        }
        start = after;
    }
    false
}

fn collect_mare_bin_bindings(stripped: &str) -> Vec<String> {
    let mut bindings = Vec::new();
    for stmt in stripped.split(';') {
        let trimmed = stmt.trim();
        let Some(rest) = trimmed.strip_prefix("let") else { continue };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let Some((lhs, rhs)) = rest.split_once('=') else { continue };
        if !contains_ident(rhs, "mare_bin") {
            continue;
        }
        let lhs = lhs.split(':').next().unwrap_or(lhs).trim();
        let lhs = lhs.strip_prefix("mut").filter(|r| r.starts_with(char::is_whitespace)).unwrap_or(lhs).trim();
        let ident: String = lhs.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        if !ident.is_empty() && !bindings.contains(&ident) {
            bindings.push(ident);
        }
    }
    bindings
}

fn scan_direct_mare_bin(path: &str, src: &str) -> Vec<String> {
    let stripped = strip_rust_comments_for_scan(src);
    let bindings = collect_mare_bin_bindings(&stripped);
    let mut violations = Vec::new();
    let needle = "Command::new(";
    let mut search_from = 0;
    while let Some(pos) = stripped[search_from..].find(needle) {
        let abs = search_from + pos;
        let open_paren = abs + needle.len() - 1;
        let mut depth = 0usize;
        let mut close_paren = None;
        for (offset, ch) in stripped[open_paren..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close_paren = Some(open_paren + offset);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = close_paren.unwrap_or(stripped.len());
        let arg = &stripped[open_paren + 1..end];
        if contains_ident(arg, "mare_bin") || bindings.iter().any(|b| contains_ident(arg, b)) {
            let line_no = stripped[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
            let line = src.lines().nth(line_no - 1).unwrap_or("").trim();
            violations.push(format!("{path}:{line_no}: {line}"));
        }
        search_from = open_paren + 1;
    }
    violations
}

/// Static scan: all integration tests in `tests/suite/` must launch `mare` through `mare_cmd()`
/// (or `Terminal::spawn` with explicit `MARE_TEST_OFFLINE=1`) rather than `Command::new(mare_bin())`.
#[test]
fn no_direct_command_mare_bin_in_suite() {
    let indirect = format!("let bin = {}();\nCommand::new(bin);", "mare_bin");
    assert!(!scan_direct_mare_bin("mem.rs", &indirect).is_empty(), "indirect mare_bin() binding must be caught");
    let indirect_ref = format!("let mut bin = {}().to_string();\nCommand::new(&bin);", "mare_bin");
    assert!(!scan_direct_mare_bin("mem.rs", &indirect_ref).is_empty(), "indirect &bin binding must be caught");
    let after_url = format!("let _ = \"http://127.0.0.1\"; Command::new({}());", "mare_bin");
    assert!(
        !scan_direct_mare_bin("mem.rs", &after_url).is_empty(),
        "Command::new(mare_bin()) after http:// literal must be caught"
    );
    let commented = format!("// Command::new({}());\nlet _ = mare_cmd();", "mare_bin");
    assert!(
        scan_direct_mare_bin("mem.rs", &commented).is_empty(),
        "commented Command::new(mare_bin()) must be ignored"
    );
    let allowed = format!(
        "TerminalCommand {{ prog: {}() }};\nenv.set_var(\"MARE_SANDBOX_HELPER\", {}());",
        "mare_bin", "mare_bin"
    );
    assert!(scan_direct_mare_bin("mem.rs", &allowed).is_empty(), "TerminalCommand and env helper must be allowed");

    let suite_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("suite");
    let mut stack = vec![suite_dir];
    let mut violations = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            violations.extend(scan_direct_mare_bin(&path.display().to_string(), &src));
        }
    }
    assert!(
        violations.is_empty(),
        "direct mare_bin() Command::new bypasses mare_cmd() offline guard:\n{}",
        violations.join("\n")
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
        if std::env::var("MARE_TEST_ALLOW_LIVE").as_deref() != Ok("1") {
            pty_env.push(("MARE_TEST_OFFLINE".into(), "1".into()));
        }
        let args = ["-p", "--model", "faux/echo", "--no-session", "--yolo", "hi"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        let cwd = env.cwd.to_string_lossy().into_owned();
        let (mut term, mut reader, _writer) = mare_binding::platform::Terminal::spawn(
            mare_binding::platform::TerminalCommand {
                prog: mare_bin(),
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
