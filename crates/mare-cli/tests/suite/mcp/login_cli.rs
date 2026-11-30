//! `mare mcp login` headless CLI OAuth paste fallback on a tty.

use super::*;

/// Headless `mcp/cli` login on a tty invokes `req.ask` so a pasted redirect URL completes login
/// even without a connected UI.
#[tokio::test]
async fn mcp_cli_login_event_invokes_ask_on_tty_without_ui() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = servers(json!({
            "oauth_srv": { "url": "http://127.0.0.1:1/mcp", "oauth": true }
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        let (code, pasted_url, out): (i64, String, String) = eval(
            &h,
            r#"local got_paste = nil
               mare.mcp.oauth_begin = function()
                 local login = {
                   url = "http://127.0.0.1:9/authorize?state=st1",
                   redirect = "http://127.0.0.1:12345/callback",
                 }
                 function login:paste(u) got_paste = u end
                 function login:finish()
                   local deadline = mare.task.clock() + 1000
                   while not got_paste and mare.task.clock() < deadline do
                     mare.task.sleep(20)
                   end
                   if not got_paste then error("paste was never called") end
                 end
                 return login
               end
               local req = {
                 action = "login",
                 server = "oauth_srv",
                 tty = true,
                 ask = function()
                   return "http://127.0.0.1:12345/callback?code=abc&state=st1"
                 end,
                 lines = {},
                 code = 0,
               }
               C.cordis:get("bus"):emit("mcp/cli", req)
               return req.code, tostring(got_paste or ""), table.concat(req.lines, "\n")"#,
        )
        .await;
        assert_eq!(code, 0, "mcp/cli login should succeed via pasted callback: {out}");
        assert_eq!(pasted_url, "http://127.0.0.1:12345/callback?code=abc&state=st1");
        h.shutdown().await;
    })
    .await
}

/// Real `mare mcp login <server>` process on a PTY reads a pasted OAuth callback URL from stdin,
/// exchanges the code against the loopback token endpoint, and persists the credentials.
#[test]
fn mcp_cli_login_pty_reads_pasted_callback_from_stdin() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let meta_body = format!(
        r#"{{"issuer":"http://127.0.0.1:{port}/mcp","authorization_endpoint":"http://127.0.0.1:{port}/authorize","token_endpoint":"http://127.0.0.1:{port}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
    );
    let token_body = r#"{"access_token":"cli-pasted-token","token_type":"bearer","expires_in":3600}"#;

    let server = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let resp = if first.contains("/.well-known/oauth-authorization-server") {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{meta_body}",
                            meta_body.len()
                        )
                    } else if first.starts_with("POST /token") {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{token_body}",
                            token_body.len()
                        )
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10)); // sleep-ok: mock OAuth server accept poll
                }
                Err(_) => break,
            }
        }
    });

    let home = tempfile::tempdir().unwrap();
    let config_dir = home.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let mcp_cfg = json!({
        "mcpServers": {
            "oauth_srv": {
                "url": format!("http://127.0.0.1:{port}/mcp"),
                "oauth": { "client_id": "test-client" }
            }
        }
    });
    std::fs::write(config_dir.join("mcp.json"), mcp_cfg.to_string()).unwrap();

    let mut p = MareCmd::new()
        .home_dir(home.path())
        .args(["mcp", "login", "oauth_srv"])
        .env("BROWSER", "true")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .pty(120, 30);

    p.wait_text("authorization URL", |s| {
        s.contains("Open this address to log in: ") && s.contains("state=") && s.contains("redirect_uri=")
    });
    let text = p.text();
    let auth_url = text
        .lines()
        .find_map(|l| l.split_once("Open this address to log in: ").map(|(_, rest)| rest.trim()))
        .expect("authorization URL line missing");
    // PTY line wrapping at 120 cols can split long URLs across lines; extract from the full text.
    let collapsed: String = text
        .split_once("Open this address to log in: ")
        .map(|(_, rest)| rest.replace("\r\n", "").replace('\n', ""))
        .unwrap_or_else(|| auth_url.to_string());
    let raw_url = collapsed.split_whitespace().next().unwrap_or(auth_url);
    let parsed = url::Url::parse(raw_url).unwrap_or_else(|e| panic!("bad auth url {raw_url:?}: {e}\n{text}"));
    let mut redirect_uri = None;
    let mut state = None;
    for (k, v) in parsed.query_pairs() {
        if k == "redirect_uri" {
            redirect_uri = Some(v.into_owned());
        } else if k == "state" {
            state = Some(v.into_owned());
        }
    }
    let callback = format!(
        "{}?code=pasted-code&state={}\r\n",
        redirect_uri.expect("redirect_uri query param"),
        state.expect("state query param")
    );
    p.send(callback.as_bytes());
    let exited_ok = p.wait_exit(5);
    stop.store(true, Ordering::Release);
    let _ = server.join();
    let final_text = p.text();
    assert!(exited_ok, "mare mcp login exited non-zero:\n{final_text}");
    assert!(final_text.contains("Logged in to oauth_srv"), "missing success message:\n{final_text}");

    let oauth_dir = home.path().join("state/mcp-oauth");
    let cred_file = std::fs::read_dir(&oauth_dir)
        .unwrap_or_else(|e| panic!("missing {}: {e}", oauth_dir.display()))
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "json"))
        .expect("stored OAuth credential file");
    let creds = std::fs::read_to_string(&cred_file).unwrap();
    assert!(creds.contains("cli-pasted-token"), "stored credentials missing token: {creds}");
}

/// `/mcp login` rejects a non-oauth server, `/mcp logout` rejects a nonexistent server, and
/// under SSH with a connected UI `/mcp login` accepts a pasted callback URL and reconnects an eager
/// server after login.
#[tokio::test]
async fn mcp_login_rejects_non_oauth_logout_nonexistent_and_ssh_paste_reconnects_eager() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("SSH_CONNECTION", "10.0.0.1 1234 10.0.0.2 22");
        let fake = Fake::new(&env, "login-cmd");
        let cfg = servers(json!({
            "stdio_srv": with(fake.entry(json!({ "tools": ["echo"] })), json!({ "tier": "deferred" })),
            "oauth_srv": { "url": "http://127.0.0.1:1/mcp", "oauth": true, "tier": "direct" },
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);

        let (non_oauth_msg, missing_logout_msg, ssh_pasted, reconnected): (String, String, String, bool) = eval(
            &h,
            r#"local CM = C.cordis:get("commands")
               local notes = {}
               mare.ui.notify = function(msg, lvl)
                 notes[#notes + 1] = tostring(lvl or "info") .. ":" .. tostring(msg)
               end
               -- 1. /mcp login rejects non-oauth server
               CM:run("/mcp login stdio_srv")
               mare.task.sleep(50)
               local non_oauth = table.concat(notes, "\n")
               notes = {}
               -- 2. /mcp logout rejects nonexistent server
               CM:run("/mcp logout does_not_exist")
               local missing_logout = table.concat(notes, "\n")
               notes = {}
               -- 3. SSH + connected UI: /mcp login opens input, pastes URL, and reconnects eager server
               mare.ui.connected = function() return true end
               local got_paste, reconnect_calls = "", 0
               mare.ui.input = function()
                 return "http://127.0.0.1:44444/callback?code=ssh-code&state=st"
               end
               mare.mcp.oauth_begin = function()
                 local login = {
                   url = "http://127.0.0.1:9/authorize?state=st",
                   redirect = "http://127.0.0.1:44444/callback",
                 }
                 function login:paste(u) got_paste = u end
                 function login:finish()
                   local deadline = mare.task.clock() + 2000
                   while got_paste == "" and mare.task.clock() < deadline do mare.task.sleep(10) end
                   assert(got_paste ~= "", "SSH paste callback never arrived")
                   mare.mcp.has_credentials = function() return true end
                 end
                 return login
               end
               local orig_connect = mare.mcp.connect
               mare.mcp.connect = function(spec)
                 if spec and spec.name == "oauth_srv" then
                   reconnect_calls = reconnect_calls + 1
                   error("stub-reconnected")
                 end
                 return orig_connect(spec)
               end
               CM:run("/mcp login oauth_srv")
               local deadline = mare.task.clock() + 2000
               while reconnect_calls == 0 and mare.task.clock() < deadline do mare.task.sleep(20) end
               mare.mcp.connect = orig_connect
               return non_oauth, missing_logout, got_paste, reconnect_calls >= 1"#,
        )
        .await;
        assert!(non_oauth_msg.contains("no `oauth` configured"), "{non_oauth_msg}");
        assert!(missing_logout_msg.contains("no MCP server named does_not_exist"), "{missing_logout_msg}");
        assert_eq!(ssh_pasted, "http://127.0.0.1:44444/callback?code=ssh-code&state=st");
        assert!(reconnected, "eager OAuth server must reconnect automatically after login");
        h.shutdown().await;
    })
    .await
}

async fn read_http_request(s: &mut tokio::net::TcpStream) -> (String, String) {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = 0usize;
    while let Ok(n) = s.read(&mut tmp).await {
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
    let body = header_end.and_then(|e| req.get(e..)).unwrap_or("").to_string();
    (req, body)
}

/// Regression (#277): when a stored refresh token is definitively rejected (`invalid_grant`),
/// the rejected credentials are invalidated, the server transitions to `needs_login`, and
/// `/mcp` exposes a Login action.
#[tokio::test]
async fn repro_277_mcp_rejected_refresh_token_transitions_to_needs_login_and_exposes_login_action() {
    use tokio::io::AsyncWriteExt;

    local(async {
        let env = TestEnv::new().await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let mcp_url = format!("{origin}/mcp");
        let origin_srv = origin.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let (req, _) = read_http_request(&mut s).await;
                let first = req.lines().next().unwrap_or("");
                let path = first.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("");
                let meta_body = format!(
                    r#"{{"issuer":"{origin_srv}","authorization_endpoint":"{origin_srv}/authorize","token_endpoint":"{origin_srv}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                );
                let (status, headers, body) = match path {
                    "/.well-known/oauth-authorization-server" => (
                        "200 OK",
                        "Content-Type: application/json\r\n".to_string(),
                        meta_body,
                    ),
                    "/token" => (
                        "400 Bad Request",
                        "Content-Type: application/json\r\n".to_string(),
                        r#"{"error":"invalid_grant","error_description":"refresh token revoked"}"#.to_string(),
                    ),
                    "/mcp" => (
                        "401 Unauthorized",
                        format!(r#"WWW-Authenticate: Bearer realm="mcp", resource_metadata="{origin_srv}/.well-known/oauth-protected-resource""#).to_string()
                            + "\r\n",
                        String::new(),
                    ),
                    _ => ("404 Not Found", String::new(), String::new()),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let cred_path = mare_binding::mcp::oauth_file("oauth_srv", &mcp_url);
        std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();
        std::fs::write(
            &cred_path,
            serde_json::json!({
                "client_id": "test-client",
                "token_response": {
                    "access_token": "expired-tok",
                    "token_type": "Bearer",
                    "expires_in": 1,
                    "refresh_token": "revoked-rt"
                },
                "granted_scopes": [],
                "token_received_at": 1
            })
            .to_string(),
        )
        .unwrap();

        let cfg = servers(json!({
            "oauth_srv": { "url": mcp_url, "oauth": { "client_id": "test-client" }, "tier": "direct" }
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "M", h.service_table("mcp").unwrap());

        wait_until(15, "oauth_srv settles after rejected refresh", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"for _, s in ipairs(M:list_servers().data) do
                         if s.name == "oauth_srv" and s.state ~= "connecting" and s.state ~= "idle" then
                           return true
                         end
                       end
                       return false"#,
                )
                .await
            }
        })
        .await;

        let (state, err_msg, creds_still_on_disk, panel_actions): (String, String, bool, String) = eval(
            &h,
            &format!(
                r#"local st, err = "", ""
                   for _, s in ipairs(M:list_servers().data) do
                     if s.name == "oauth_srv" then st, err = s.state, tostring(s.error or "") end
                   end
                   local has_creds = mare.mcp.has_credentials("oauth_srv", {:?})
                   local CM = C.cordis:get("commands")
                   mare.ui.connected = function() return true end
                   local step, actions = 0, {{}}
                   mare.ui.select = function(opts)
                     step = step + 1
                     if step == 1 then
                       for i, it in ipairs(opts.items or {{}}) do
                         if it.label:find("^oauth_srv%s+%[") then return i end
                       end
                       return nil
                     else
                       for _, it in ipairs(opts.items or {{}}) do
                         actions[#actions + 1] = type(it) == "table" and it.label or tostring(it)
                       end
                       return nil
                     end
                   end
                   CM:run("/mcp")
                   return st, err, has_creds, table.concat(actions, ",") "#,
                mcp_url
            ),
        )
        .await;

        srv.abort();
        h.shutdown().await;

        assert_eq!(
            state, "needs_login",
            "rejected refresh token (invalid_grant) should transition server to needs_login, got state={state:?} err={err_msg:?} creds_still_on_disk={creds_still_on_disk}"
        );
        assert!(!creds_still_on_disk, "rejected credentials should be invalidated from disk");
        assert!(
            panel_actions.split(',').any(|a| a == "Login"),
            "/mcp panel must expose Login recovery action, got: {panel_actions:?}"
        );
    })
    .await
}

/// Regression (#277): when token refresh is temporarily throttled (HTTP 429), stored credentials
/// stay on disk, the server enters `error` (not `needs_login`), automatic retries back off
/// without hammering `/token`, `/mcp` exposes both `Login` and `Reconnect`, and an explicit
/// `/mcp reconnect` bypasses backoff and recovers once `/token` succeeds.
#[tokio::test]
async fn mcp_transient_refresh_throttling_keeps_credentials_backs_off_and_exposes_retry_and_login() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;

    local(async {
        let env = TestEnv::new().await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let mcp_url = format!("{origin}/mcp");
        let origin_srv = origin.clone();
        let token_hits = Arc::new(AtomicUsize::new(0));
        let token_hits_srv = token_hits.clone();
        let recover = Arc::new(AtomicBool::new(false));
        let recover_srv = recover.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let (req, body_str) = read_http_request(&mut s).await;
                let first = req.lines().next().unwrap_or("");
                let path = first.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("");
                let meta_body = format!(
                    r#"{{"issuer":"{origin_srv}","authorization_endpoint":"{origin_srv}/authorize","token_endpoint":"{origin_srv}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                );
                let (status, headers, body) = match path {
                    "/.well-known/oauth-authorization-server" => (
                        "200 OK",
                        "Content-Type: application/json\r\n".to_string(),
                        meta_body,
                    ),
                    "/token" => {
                        token_hits_srv.fetch_add(1, Ordering::SeqCst);
                        if recover_srv.load(Ordering::SeqCst) {
                            (
                                "200 OK",
                                "Content-Type: application/json\r\n".to_string(),
                                r#"{"access_token":"fresh-tok","token_type":"Bearer","expires_in":3600,"refresh_token":"good-rt-2"}"#
                                    .to_string(),
                            )
                        } else {
                            (
                                "429 Too Many Requests",
                                "Content-Type: application/json\r\nRetry-After: 30\r\n".to_string(),
                                r#"{"error":"temporarily_unavailable","error_description":"rate limited"}"#.to_string(),
                            )
                        }
                    }
                    "/mcp" => {
                        if req.contains("Authorization: Bearer fresh-tok") || req.contains("authorization: Bearer fresh-tok") {
                            let rpc: serde_json::Value = serde_json::from_str(&body_str).unwrap_or_default();
                            let method = rpc.get("method").and_then(|v| v.as_str()).unwrap_or("");
                            let id = rpc.get("id").cloned().unwrap_or(json!(1));
                            match method {
                                "initialize" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\nMCP-Session-Id: sess-1\r\n".to_string(),
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "protocolVersion": "2025-03-26",
                                            "capabilities": { "tools": {} },
                                            "serverInfo": { "name": "mock", "version": "1.0" }
                                        }
                                    })
                                    .to_string(),
                                ),
                                "notifications/initialized" => ("202 Accepted", String::new(), String::new()),
                                "tools/list" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n".to_string(),
                                    json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [] } }).to_string(),
                                ),
                                _ => ("202 Accepted", String::new(), String::new()),
                            }
                        } else {
                            (
                                "401 Unauthorized",
                                "WWW-Authenticate: Bearer realm=\"mcp\"\r\n".to_string(),
                                String::new(),
                            )
                        }
                    }
                    _ => ("404 Not Found", String::new(), String::new()),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let cred_path = mare_binding::mcp::oauth_file("throttle_srv", &mcp_url);
        std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();
        std::fs::write(
            &cred_path,
            serde_json::json!({
                "client_id": "test-client",
                "token_response": {
                    "access_token": "expired-tok",
                    "token_type": "Bearer",
                    "expires_in": 1,
                    "refresh_token": "good-rt"
                },
                "granted_scopes": [],
                "token_received_at": 1
            })
            .to_string(),
        )
        .unwrap();

        let cfg = servers(json!({
            "throttle_srv": { "url": mcp_url, "oauth": { "client_id": "test-client" }, "tier": "direct" }
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "M", h.service_table("mcp").unwrap());

        wait_until(15, "throttle_srv settles after 429 refresh throttling", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"for _, s in ipairs(M:list_servers().data) do
                         if s.name == "throttle_srv" and s.state ~= "connecting" and s.state ~= "idle" then
                           return true
                         end
                       end
                       return false"#,
                )
                .await
            }
        })
        .await;

        let hits_after_initial = token_hits.load(Ordering::SeqCst);
        assert_eq!(hits_after_initial, 1, "throttled refresh must not hammer /token in tight retries");

        let (state, creds_kept, panel_actions, backoff_code, backoff_msg): (String, bool, String, String, String) = eval(
            &h,
            &format!(
                r#"local st = ""
                   for _, s in ipairs(M:list_servers().data) do
                     if s.name == "throttle_srv" then st = s.state end
                   end
                   local has_creds = mare.mcp.has_credentials("throttle_srv", {:?})
                   local CM = C.cordis:get("commands")
                   mare.ui.connected = function() return true end
                   local step, actions = 0, {{}}
                   mare.ui.select = function(opts)
                     step = step + 1
                     if step == 1 then
                       for i, it in ipairs(opts.items or {{}}) do
                         if it.label:find("^throttle_srv%s+%[") then return i end
                       end
                       return nil
                     else
                       for _, it in ipairs(opts.items or {{}}) do
                         actions[#actions + 1] = type(it) == "table" and it.label or tostring(it)
                       end
                       return nil
                     end
                   end
                   CM:run("/mcp")
                   -- Advance clock +5000ms (past the 2s default backoff, still inside Retry-After: 30s)
                   -- to verify loopback Retry-After actually propagated into backoff.
                   local orig_clock = mare.task.clock
                   mare.task.clock = function() return orig_clock() + 5000 end
                   M:list_tools({{ server = "throttle_srv", connect = true }})
                   local rok, rerr = pcall(M.read_resource, M, "throttle_srv", "test://x")
                   mare.task.clock = orig_clock
                   local bcode = (not rok and type(rerr) == "table" and rerr.code) or ""
                   local bmsg = (not rok and tostring(rerr)) or ""
                   return st, has_creds, table.concat(actions, ","), bcode, bmsg "#,
                mcp_url
            ),
        )
        .await;

        assert_eq!(state, "error", "transient refresh throttling should keep server in error, not needs_login");
        assert!(creds_kept, "transient refresh throttling must keep stored credentials on disk");
        assert!(
            panel_actions.split(',').any(|a| a == "Reconnect") && panel_actions.split(',').any(|a| a == "Login"),
            "/mcp error panel for OAuth server must expose both Reconnect and Login, got: {panel_actions:?}"
        );
        assert_eq!(
            backoff_code, "mcp.connect_failed",
            "request during Retry-After backoff window must fail with contract-declared mcp.connect_failed (got {backoff_msg:?})"
        );
        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            hits_after_initial,
            "loopback Retry-After: 30 must suppress /token even after +5s (past 2s default backoff)"
        );

        // Advance clock past the 30s Retry-After window (+31s): implicit reconnect now attempts /token once.
        eval::<()>(
            &h,
            r#"local orig_clock = mare.task.clock
               mare.task.clock = function() return orig_clock() + 31000 end
               M:list_tools({ server = "throttle_srv", connect = true })
               mare.task.clock = orig_clock"#,
        )
        .await;
        let hits_after_expiry = token_hits.load(Ordering::SeqCst);
        assert_eq!(
            hits_after_expiry,
            hits_after_initial + 1,
            "once 30s Retry-After window expires, implicit reconnect should retry /token once"
        );

        // Once the server recovers, explicit `/mcp reconnect` clears backoff and connects immediately.
        recover.store(true, Ordering::SeqCst);
        let recovered_state: String = eval(
            &h,
            r#"local res = M:reconnect("throttle_srv")
               return res.state"#,
        )
        .await;
        assert_eq!(recovered_state, "connected", "explicit reconnect must clear backoff and recover");
        assert_eq!(token_hits.load(Ordering::SeqCst), hits_after_expiry + 1);

        srv.abort();
        h.shutdown().await;
    })
    .await
}

/// Regression (#277): when an OAuth MCP server is already connected and a subsequent tool call
/// triggers token refresh throttling (HTTP 429 with `Retry-After`), the client disconnects,
/// server state transitions to `error`, credentials remain on disk, and repeated tool calls or
/// implicit reconnects during the backoff window trigger zero extra `/token` requests.
#[tokio::test]
async fn mcp_connected_service_respects_refresh_backoff_after_runtime_429() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;

    local(async {
        let env = TestEnv::new().await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let mcp_url = format!("{origin}/mcp");
        let origin_srv = origin.clone();
        let token_hits = Arc::new(AtomicUsize::new(0));
        let token_hits_srv = token_hits.clone();
        let expire_tok1 = Arc::new(AtomicBool::new(false));
        let expire_tok1_srv = expire_tok1.clone();
        let recover = Arc::new(AtomicBool::new(false));
        let recover_srv = recover.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let (req, body_str) = read_http_request(&mut s).await;
                let first = req.lines().next().unwrap_or("");
                let method_http = first.split_whitespace().next().unwrap_or("");
                let path = first.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("");
                let meta_body = format!(
                    r#"{{"issuer":"{origin_srv}","authorization_endpoint":"{origin_srv}/authorize","token_endpoint":"{origin_srv}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                );
                let has_tok1 = req.contains("Bearer tok-1");
                let has_tok2 = req.contains("Bearer tok-2");
                let authed = has_tok2 || (has_tok1 && !expire_tok1_srv.load(Ordering::SeqCst));
                let (status, headers, body) = match path {
                    "/.well-known/oauth-authorization-server" => (
                        "200 OK",
                        "Content-Type: application/json\r\n".to_string(),
                        meta_body,
                    ),
                    "/token" => {
                        token_hits_srv.fetch_add(1, Ordering::SeqCst);
                        if recover_srv.load(Ordering::SeqCst) {
                            (
                                "200 OK",
                                "Content-Type: application/json\r\n".to_string(),
                                r#"{"access_token":"tok-2","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-2"}"#
                                    .to_string(),
                            )
                        } else {
                            (
                                "429 Too Many Requests",
                                "Content-Type: application/json\r\nRetry-After: 30\r\n".to_string(),
                                r#"{"error":"temporarily_unavailable","error_description":"rate limited"}"#.to_string(),
                            )
                        }
                    }
                    "/mcp" if !authed => (
                        "401 Unauthorized",
                        "WWW-Authenticate: Bearer realm=\"mcp\"\r\n".to_string(),
                        String::new(),
                    ),
                    "/mcp" if method_http == "GET" => ("405 Method Not Allowed", String::new(), String::new()),
                    "/mcp" => {
                        let rpc: serde_json::Value = serde_json::from_str(&body_str).unwrap_or_default();
                        let method = rpc.get("method").and_then(|v| v.as_str()).unwrap_or("");
                        let id = rpc.get("id").cloned().unwrap_or(json!(1));
                        match method {
                            "initialize" => (
                                "200 OK",
                                "Content-Type: application/json\r\nMCP-Session-Id: sess-conn\r\n".to_string(),
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": "2025-03-26",
                                        "capabilities": { "tools": {} },
                                        "serverInfo": { "name": "mock-conn", "version": "1.0" }
                                    }
                                })
                                .to_string(),
                            ),
                            "notifications/initialized" => ("202 Accepted", String::new(), String::new()),
                            "tools/list" => (
                                "200 OK",
                                "Content-Type: application/json\r\n".to_string(),
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "tools": [{
                                            "name": "ping",
                                            "description": "ping tool",
                                            "inputSchema": { "type": "object", "properties": {} }
                                        }]
                                    }
                                })
                                .to_string(),
                            ),
                            "tools/call" => (
                                "200 OK",
                                "Content-Type: application/json\r\n".to_string(),
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "content": [{ "type": "text", "text": "pong" }], "isError": false }
                                })
                                .to_string(),
                            ),
                            _ => ("202 Accepted", String::new(), String::new()),
                        }
                    }
                    _ => ("404 Not Found", String::new(), String::new()),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let cred_path = mare_binding::mcp::oauth_file("conn_srv", &mcp_url);
        std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();
        std::fs::write(
            &cred_path,
            serde_json::json!({
                "client_id": "test-client",
                "token_response": {
                    "access_token": "tok-1",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "refresh_token": "rt-1"
                },
                "granted_scopes": [],
                "token_received_at": now
            })
            .to_string(),
        )
        .unwrap();

        let cfg = servers(json!({
            "conn_srv": { "url": mcp_url, "oauth": { "client_id": "test-client" }, "tier": "direct" }
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "M", h.service_table("mcp").unwrap());
        global(&h, "T", h.service_table("tools").unwrap());

        wait_until(15, "conn_srv connects and registers ping", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"local ok = false
                       for _, s in ipairs(M:list_servers().data) do
                         if s.name == "conn_srv" and s.state == "connected" then ok = true end
                       end
                       return ok and T:get("mcp__conn_srv__ping") ~= nil"#,
                )
                .await
            }
        })
        .await;

        // 1. Initial tool call succeeds through the real tool execution pipeline (`T:execute`).
        let first_res: String = eval(
            &h,
            r#"local r = T:execute({ id = "c1", name = "mcp__conn_srv__ping", arguments = {} }, {})
               assert(not r.is_error, mare.json.encode(r.content))
               return mare.json.encode(r.content)"#,
        )
        .await;
        assert!(first_res.contains("pong"), "expected pong, got: {first_res:?}");
        assert_eq!(token_hits.load(Ordering::SeqCst), 0);

        // 2. Expire tok-1 and throttle /token (429 + Retry-After: 30).
        expire_tok1.store(true, Ordering::SeqCst);
        let (first_fail_err, first_refused, state_after_429, creds_kept, second_fail_err, second_refused): (
            bool,
            bool,
            String,
            bool,
            bool,
            bool,
        ) = eval(
            &h,
            &format!(
                r#"local r1 = T:execute({{ id = "c2", name = "mcp__conn_srv__ping", arguments = {{}} }}, {{}})
                   local st = ""
                   for _, s in ipairs(M:list_servers().data) do
                     if s.name == "conn_srv" then st = s.state end
                   end
                   local has_creds = mare.mcp.has_credentials("conn_srv", {:?})
                   -- Advance clock +5000ms (past 2s default, inside 30s Retry-After) and invoke tool
                   -- through the real pipeline + implicit list_tools reconnect: zero extra /token hits.
                   local orig_clock = mare.task.clock
                   mare.task.clock = function() return orig_clock() + 5000 end
                   local r2 = T:execute({{ id = "c3", name = "mcp__conn_srv__ping", arguments = {{}} }}, {{}})
                   M:list_tools({{ server = "conn_srv", connect = true }})
                   mare.task.clock = orig_clock
                   return r1.is_error == true, r1.refused == true, st, has_creds, r2.is_error == true, r2.refused == true"#,
                mcp_url
            ),
        )
        .await;

        assert!(first_fail_err, "tool call hitting 429 refresh must fail");
        assert!(!first_refused, "first 429 failure must not be refused as stale definition");
        assert_eq!(state_after_429, "error", "connected server hitting 429 refresh must transition to error");
        assert!(creds_kept, "429 refresh throttling must keep credentials on disk");
        assert!(second_fail_err, "tool call during refresh backoff must fail without refreshing");
        assert!(
            !second_refused,
            "tool call during refresh backoff must reach client_of backoff, not be refused by pipeline_guard is_current"
        );
        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            1,
            "connected service must perform zero extra /token requests during backoff window"
        );

        // 3. Once Retry-After: 30s expires and /token recovers, a normal pipeline tool call
        // implicitly reconnects and succeeds WITHOUT requiring manual `/mcp reconnect`.
        recover.store(true, Ordering::SeqCst);
        let (auto_state, auto_out, auto_refused): (String, String, bool) = eval(
            &h,
            r#"local orig_clock = mare.task.clock
               mare.task.clock = function() return orig_clock() + 31000 end
               local r = T:execute({ id = "c4", name = "mcp__conn_srv__ping", arguments = {} }, {})
               mare.task.clock = orig_clock
               assert(not r.is_error, mare.json.encode(r))
               local st = ""
               for _, s in ipairs(M:list_servers().data) do
                 if s.name == "conn_srv" then st = s.state end
               end
               return st, mare.json.encode(r.content), r.refused == true"#,
        )
        .await;
        assert_eq!(auto_state, "connected", "normal pipeline call after backoff expiry must auto-reconnect");
        assert!(!auto_refused, "tool call after backoff expiry must not be refused by is_current");
        assert!(auto_out.contains("pong"), "expected pong after automatic reconnect, got: {auto_out:?}");
        assert_eq!(token_hits.load(Ordering::SeqCst), 2);

        srv.abort();
        h.shutdown().await;
    })
    .await
}

/// Regression (#277): typed OAuth refresh errors (`mcp.refresh_transient` with `retry_after_ms`
/// and `mcp.auth_required` with `refresh_rejected`) propagate cleanly across the Rust->Lua
/// boundary for `get_prompt`, `read_resource`, and `list_changed` refreshes (`watch`).
#[tokio::test]
async fn mcp_typed_refresh_errors_propagate_for_resources_prompts_and_list_changed_refresh() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Notify;

    local(async {
        let env = TestEnv::new().await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let mcp_url = format!("{origin}/mcp");
        let origin_srv = origin.clone();

        // token_mode: 0 = 200 OK (issues next tok-N), 1 = 429 Retry-After: 30, 2 = 400 invalid_grant
        let token_mode = Arc::new(AtomicU8::new(0));
        let token_mode_srv = token_mode.clone();
        // active_tok: which token number ("tok-<N>") is currently accepted by /mcp; 0 rejects all
        let active_tok = Arc::new(AtomicUsize::new(1));
        let active_tok_srv = active_tok.clone();
        let next_tok_num = Arc::new(AtomicUsize::new(2));
        let next_tok_num_srv = next_tok_num.clone();
        let token_hits = Arc::new(AtomicUsize::new(0));
        let token_hits_srv = token_hits.clone();
        let sse_ready = Arc::new(AtomicUsize::new(0));
        let sse_ready_srv = sse_ready.clone();
        let send_list_changed = Arc::new(Notify::new());
        let send_list_changed_srv = send_list_changed.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let origin_conn = origin_srv.clone();
                let token_mode = token_mode_srv.clone();
                let active_tok = active_tok_srv.clone();
                let next_tok_num = next_tok_num_srv.clone();
                let token_hits = token_hits_srv.clone();
                let sse_ready = sse_ready_srv.clone();
                let send_list_changed = send_list_changed_srv.clone();
                tokio::spawn(async move {
                    let (req, body_str) = read_http_request(&mut s).await;
                    let first = req.lines().next().unwrap_or("");
                    let method_http = first.split_whitespace().next().unwrap_or("");
                    let path = first.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("");
                    let meta_body = format!(
                        r#"{{"issuer":"{origin_conn}","authorization_endpoint":"{origin_conn}/authorize","token_endpoint":"{origin_conn}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                    );
                    let cur_tok = active_tok.load(Ordering::SeqCst);
                    let authed = cur_tok > 0 && req.contains(&format!("Bearer tok-{cur_tok}"));

                    if path == "/mcp" && method_http == "GET" && authed {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                        if s.write_all(head.as_bytes()).await.is_ok() {
                            let _ = s.flush().await;
                            sse_ready.fetch_add(1, Ordering::SeqCst);
                            send_list_changed.notified().await;
                            let ev = "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\r\n\r\n";
                            let _ = s.write_all(ev.as_bytes()).await;
                            let _ = s.flush().await;
                            // Hold stream briefly so client processes the SSE frame before EOF.
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                        return;
                    }

                    let (status, headers, body) = match path {
                        "/.well-known/oauth-authorization-server" => (
                            "200 OK",
                            "Content-Type: application/json\r\n".to_string(),
                            meta_body,
                        ),
                        "/token" => {
                            token_hits.fetch_add(1, Ordering::SeqCst);
                            match token_mode.load(Ordering::SeqCst) {
                                0 => {
                                    let n = next_tok_num.fetch_add(1, Ordering::SeqCst);
                                    active_tok.store(n, Ordering::SeqCst);
                                    (
                                        "200 OK",
                                        "Content-Type: application/json\r\n".to_string(),
                                        format!(
                                            r#"{{"access_token":"tok-{n}","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-{n}"}}"#
                                        ),
                                    )
                                }
                                1 => (
                                    "429 Too Many Requests",
                                    "Content-Type: application/json\r\nRetry-After: 30\r\n".to_string(),
                                    r#"{"error":"temporarily_unavailable","error_description":"rate limited"}"#
                                        .to_string(),
                                ),
                                _ => (
                                    "400 Bad Request",
                                    "Content-Type: application/json\r\n".to_string(),
                                    r#"{"error":"invalid_grant","error_description":"refresh token revoked"}"#
                                        .to_string(),
                                ),
                            }
                        }
                        "/mcp" if !authed => (
                            "401 Unauthorized",
                            "WWW-Authenticate: Bearer realm=\"mcp\"\r\n".to_string(),
                            String::new(),
                        ),
                        "/mcp" => {
                            let rpc: serde_json::Value = serde_json::from_str(&body_str).unwrap_or_default();
                            let method = rpc.get("method").and_then(|v| v.as_str()).unwrap_or("");
                            let id = rpc.get("id").cloned().unwrap_or(json!(1));
                            match method {
                                "initialize" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\nMCP-Session-Id: sess-typed\r\n".to_string(),
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "protocolVersion": "2025-03-26",
                                            "capabilities": {
                                                "tools": { "listChanged": true },
                                                "resources": {},
                                                "prompts": {}
                                            },
                                            "serverInfo": { "name": "mock-typed", "version": "1.0" }
                                        }
                                    })
                                    .to_string(),
                                ),
                                "notifications/initialized" => ("202 Accepted", String::new(), String::new()),
                                "tools/list" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n".to_string(),
                                    json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [] } }).to_string(),
                                ),
                                "resources/list" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n".to_string(),
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "resources": [{ "uri": "test://doc", "name": "doc" }] }
                                    })
                                    .to_string(),
                                ),
                                "resources/templates/list" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n".to_string(),
                                    json!({ "jsonrpc": "2.0", "id": id, "result": { "resourceTemplates": [] } })
                                        .to_string(),
                                ),
                                "resources/read" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n".to_string(),
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "contents": [{ "uri": "test://doc", "text": "hello-resource" }] }
                                    })
                                    .to_string(),
                                ),
                                "prompts/list" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n".to_string(),
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "prompts": [{ "name": "greet", "description": "greet prompt" }] }
                                    })
                                    .to_string(),
                                ),
                                "prompts/get" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n".to_string(),
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "description": "greet",
                                            "messages": [{ "role": "user", "content": { "type": "text", "text": "hi-prompt" } }]
                                        }
                                    })
                                    .to_string(),
                                ),
                                _ => ("202 Accepted", String::new(), String::new()),
                            }
                        }
                        _ => ("404 Not Found", String::new(), String::new()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });

        let write_creds = |tok_num: usize| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            let cred_path = mare_binding::mcp::oauth_file("typed_srv", &mcp_url);
            std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();
            std::fs::write(
                &cred_path,
                serde_json::json!({
                    "client_id": "test-client",
                    "token_response": {
                        "access_token": format!("tok-{tok_num}"),
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "refresh_token": format!("rt-{tok_num}")
                    },
                    "granted_scopes": [],
                    "token_received_at": now
                })
                .to_string(),
            )
            .unwrap();
        };
        write_creds(1);

        let cfg = servers(json!({
            "typed_srv": { "url": mcp_url, "oauth": { "client_id": "test-client" }, "tier": "direct" }
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "M", h.service_table("mcp").unwrap());

        wait_until(15, "typed_srv connects", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"for _, s in ipairs(M:list_servers().data) do
                         if s.name == "typed_srv" and s.state == "connected" then return true end
                       end
                       return false"#,
                )
                .await
            }
        })
        .await;

        // Path A: get_prompt succeeds first, then hits 429 (Retry-After: 30) -> unified error
        // handling enters `error` with 30s Retry-After backoff (not 2s default), keeps credentials,
        // raises contract-declared `mcp.request_failed`, and suppresses subsequent calls.
        let ok_prompt: String = eval(
            &h,
            r#"local r = M:get_prompt("typed_srv", "greet")
               return r.messages[1].content.text"#,
        )
        .await;
        assert_eq!(ok_prompt, "hi-prompt");

        active_tok.store(0, Ordering::SeqCst);
        token_mode.store(1, Ordering::SeqCst);
        let (p_code, p_msg, state_a, creds_a, second_code): (String, String, String, bool, String) = eval(
            &h,
            &format!(
                r#"local ok, err = pcall(M.get_prompt, M, "typed_srv", "greet")
                   assert(not ok, "get_prompt should fail on 429 refresh")
                   local st = ""
                   for _, s in ipairs(M:list_servers().data) do
                     if s.name == "typed_srv" then st = s.state end
                   end
                   local has_creds = mare.mcp.has_credentials("typed_srv", {:?})
                   local orig_clock = mare.task.clock
                   mare.task.clock = function() return orig_clock() + 5000 end
                   local ok2, err2 = pcall(M.read_resource, M, "typed_srv", "test://doc")
                   mare.task.clock = orig_clock
                   assert(not ok2, "read_resource during backoff should fail")
                   return (type(err) == "table" and err.code) or "",
                          tostring(err),
                          st,
                          has_creds,
                          (type(err2) == "table" and err2.code) or "" "#,
                mcp_url
            ),
        )
        .await;
        assert_eq!(p_code, "mcp.request_failed", "get_prompt must return contract-declared mcp.request_failed, got {p_msg:?}");
        assert!(
            p_msg.contains("mcp.refresh_transient"),
            "get_prompt error message should reflect typed mcp.refresh_transient, got: {p_msg:?}"
        );
        assert_eq!(state_a, "error");
        assert!(creds_a, "429 must keep credentials on disk");
        assert_eq!(second_code, "mcp.connect_failed");
        assert_eq!(token_hits.load(Ordering::SeqCst), 1, "30s Retry-After backoff must suppress extra /token hits past +5s");

        // Path B: reconnect, read_resource succeeds, then hits `invalid_grant` -> unified error
        // handling clears credentials, transitions to `needs_login`, and raises `mcp.request_failed`.
        token_mode.store(0, Ordering::SeqCst);
        let ok_res: String = eval(
            &h,
            r#"local rc = M:reconnect("typed_srv")
               assert(rc.state == "connected", tostring(rc.state))
               local r = M:read_resource("typed_srv", "test://doc")
               return r.contents[1].text"#,
        )
        .await;
        assert_eq!(ok_res, "hello-resource");

        active_tok.store(0, Ordering::SeqCst);
        token_mode.store(2, Ordering::SeqCst);
        let (r_code, r_msg, state_b, creds_b): (String, String, String, bool) = eval(
            &h,
            &format!(
                r#"local ok, err = pcall(M.read_resource, M, "typed_srv", "test://doc")
                   assert(not ok, "read_resource should fail on invalid_grant refresh")
                   local st = ""
                   for _, s in ipairs(M:list_servers().data) do
                     if s.name == "typed_srv" then st = s.state end
                   end
                   local has_creds = mare.mcp.has_credentials("typed_srv", {:?})
                   return (type(err) == "table" and err.code) or "",
                          tostring(err),
                          st,
                          has_creds"#,
                mcp_url
            ),
        )
        .await;
        assert_eq!(r_code, "mcp.request_failed", "read_resource must return contract-declared mcp.request_failed, got {r_msg:?}");
        assert!(
            r_msg.contains("mcp.auth_required"),
            "read_resource error message should reflect typed mcp.auth_required, got: {r_msg:?}"
        );
        assert_eq!(state_b, "needs_login");
        assert!(!creds_b, "invalid_grant on read_resource must remove credentials from disk");

        // Direct Rust->Lua boundary check: `client:read_resource`, `client:get_prompt`, and
        // `client:refresh` emit structured `mare.Error` tables (`code` + `data.retry_after_ms` /
        // `data.refresh_rejected`).
        active_tok.store(6, Ordering::SeqCst);
        write_creds(6);
        eval::<()>(
            &h,
            &format!(
                r#"_G._raw_c = mare.mcp.connect({{ name = "typed_srv", url = {:?}, oauth = {{ key = "typed_srv", client_id = "test-client" }} }})"#,
                mcp_url
            ),
        )
        .await;
        active_tok.store(0, Ordering::SeqCst);
        token_mode.store(1, Ordering::SeqCst);
        let (c_prompt_code, c_prompt_retry, c_refresh_code, c_refresh_retry): (String, u64, String, u64) = eval(
            &h,
            r#"local ok1, e1 = pcall(_G._raw_c.get_prompt, _G._raw_c, "greet", {})
               assert(not ok1)
               local ok2, e2 = pcall(_G._raw_c.refresh, _G._raw_c)
               assert(not ok2)
               return (type(e1) == "table" and e1.code) or "",
                      (type(e1) == "table" and type(e1.data) == "table" and e1.data.retry_after_ms) or 0,
                      (type(e2) == "table" and e2.code) or "",
                      (type(e2) == "table" and type(e2.data) == "table" and e2.data.retry_after_ms) or 0"#,
        )
        .await;
        assert_eq!(c_prompt_code, "mcp.refresh_transient");
        assert_eq!(c_prompt_retry, 30_000, "client:get_prompt must preserve loopback Retry-After: 30");
        assert_eq!(c_refresh_code, "mcp.refresh_transient");
        assert_eq!(c_refresh_retry, 30_000, "client:refresh must preserve loopback Retry-After: 30");

        token_mode.store(2, Ordering::SeqCst);
        let (c_res_code, c_res_rejected): (String, bool) = eval(
            &h,
            r#"local ok, e = pcall(_G._raw_c.read_resource, _G._raw_c, "test://doc")
               assert(not ok)
               pcall(_G._raw_c.close, _G._raw_c)
               _G._raw_c = nil
               return (type(e) == "table" and e.code) or "",
                      (type(e) == "table" and type(e.data) == "table" and e.data.refresh_rejected == true) or false"#,
        )
        .await;
        assert_eq!(c_res_code, "mcp.auth_required");
        assert!(c_res_rejected, "client:read_resource invalid_grant must carry refresh_rejected=true");

        // Path C1: list_changed refresh (`watch`) hitting 429 transitions to `error` + backoff.
        let sse_before = sse_ready.load(Ordering::SeqCst);
        active_tok.store(10, Ordering::SeqCst);
        write_creds(10);
        let rc_c1: String = eval(&h, r#"return M:reconnect("typed_srv").state"#).await;
        assert_eq!(rc_c1, "connected");
        wait_until(10, "GET /mcp SSE stream established for list_changed (429)", || {
            let sse_ready = sse_ready.clone();
            async move { sse_ready.load(Ordering::SeqCst) > sse_before }
        })
        .await;

        let hits_before_c1 = token_hits.load(Ordering::SeqCst);
        active_tok.store(0, Ordering::SeqCst);
        token_mode.store(1, Ordering::SeqCst);
        send_list_changed.notify_waiters();
        wait_until(15, "list_changed refresh 429 transitions server to error", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"for _, s in ipairs(M:list_servers().data) do
                         if s.name == "typed_srv" and s.state == "error" then return true end
                       end
                       return false"#,
                )
                .await
            }
        })
        .await;
        let hits_after_c1 = token_hits.load(Ordering::SeqCst);
        assert!(hits_after_c1 > hits_before_c1, "list_changed refresh should attempt /token");
        eval::<()>(
            &h,
            r#"local orig_clock = mare.task.clock
               mare.task.clock = function() return orig_clock() + 5000 end
               M:list_tools({ server = "typed_srv", connect = true })
               mare.task.clock = orig_clock"#,
        )
        .await;
        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            hits_after_c1,
            "list_changed 429 must establish 30s backoff blocking subsequent implicit reconnects"
        );

        // Path C2: list_changed refresh (`watch`) hitting `invalid_grant` transitions to `needs_login`.
        let sse_before_2 = sse_ready.load(Ordering::SeqCst);
        active_tok.store(20, Ordering::SeqCst);
        write_creds(20);
        let rc_c2: String = eval(&h, r#"return M:reconnect("typed_srv").state"#).await;
        assert_eq!(rc_c2, "connected");
        wait_until(10, "GET /mcp SSE stream established for list_changed (invalid_grant)", || {
            let sse_ready = sse_ready.clone();
            async move { sse_ready.load(Ordering::SeqCst) > sse_before_2 }
        })
        .await;

        active_tok.store(0, Ordering::SeqCst);
        token_mode.store(2, Ordering::SeqCst);
        send_list_changed.notify_waiters();
        wait_until(15, "list_changed refresh invalid_grant transitions server to needs_login", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"for _, s in ipairs(M:list_servers().data) do
                         if s.name == "typed_srv" and s.state == "needs_login" then return true end
                       end
                       return false"#,
                )
                .await
            }
        })
        .await;
        let creds_c2: bool = eval(&h, &format!(r#"return mare.mcp.has_credentials("typed_srv", {:?})"#, mcp_url)).await;
        assert!(!creds_c2, "list_changed invalid_grant must invalidate stored credentials");

        srv.abort();
        h.shutdown().await;
    })
    .await
}

/// Regression (#277): in `prefetch`, OAuth refresh errors (`429` throttling or `invalid_grant`)
/// on each optional list method (`resources/list`, `resources/templates/list`, `prompts/list`)
/// must propagate independently even when `tools/list` and the other optional list methods
/// succeed — while ordinary unsupported-list JSON-RPC errors still degrade gracefully to empty.
#[tokio::test]
async fn mcp_prefetch_propagates_oauth_refresh_errors_on_resources_and_prompts_list() {
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Notify;

    local(async {
        let env = TestEnv::new().await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let mcp_url = format!("{origin}/mcp");
        let origin_srv = origin.clone();

        // 0 = normal, 1 = 429 Retry-After: 30, 2 = 400 invalid_grant
        let token_mode = Arc::new(AtomicU8::new(0));
        let token_mode_srv = token_mode.clone();
        // When Some(method), ONLY that optional list method returns 401 while tools/list and the
        // other two optional list methods return 200 OK.
        let fail_method: Arc<Mutex<Option<&'static str>>> = Arc::new(Mutex::new(None));
        let fail_method_srv = fail_method.clone();
        // Verify ordinary -32601 on templates degrades gracefully during initial connect.
        let templates_unsupported = Arc::new(AtomicBool::new(true));
        let templates_unsupported_srv = templates_unsupported.clone();
        let token_hits = Arc::new(AtomicUsize::new(0));
        let token_hits_srv = token_hits.clone();
        let sse_ready = Arc::new(AtomicUsize::new(0));
        let sse_ready_srv = sse_ready.clone();
        let send_list_changed = Arc::new(Notify::new());
        let send_list_changed_srv = send_list_changed.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let origin_conn = origin_srv.clone();
                let token_mode = token_mode_srv.clone();
                let fail_method = fail_method_srv.clone();
                let templates_unsupported = templates_unsupported_srv.clone();
                let token_hits = token_hits_srv.clone();
                let sse_ready = sse_ready_srv.clone();
                let send_list_changed = send_list_changed_srv.clone();
                tokio::spawn(async move {
                    let (req, body_str) = read_http_request(&mut s).await;
                    let first = req.lines().next().unwrap_or("");
                    let method_http = first.split_whitespace().next().unwrap_or("");
                    let path = first.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("");
                    let meta_body = format!(
                        r#"{{"issuer":"{origin_conn}","authorization_endpoint":"{origin_conn}/authorize","token_endpoint":"{origin_conn}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                    );

                    let has_auth = req.contains("Bearer ptok-");
                    if path == "/mcp" && method_http == "GET" && has_auth {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                        if s.write_all(head.as_bytes()).await.is_ok() {
                            let _ = s.flush().await;
                            sse_ready.fetch_add(1, Ordering::SeqCst);
                            send_list_changed.notified().await;
                            let ev = "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/resources/list_changed\"}\r\n\r\n";
                            let _ = s.write_all(ev.as_bytes()).await;
                            let _ = s.flush().await;
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                        return;
                    }

                    let (status, headers, body) = match path {
                        "/.well-known/oauth-authorization-server" => (
                            "200 OK",
                            "Content-Type: application/json\r\n".to_string(),
                            meta_body,
                        ),
                        "/token" => {
                            token_hits.fetch_add(1, Ordering::SeqCst);
                            match token_mode.load(Ordering::SeqCst) {
                                1 => (
                                    "429 Too Many Requests",
                                    "Content-Type: application/json\r\nRetry-After: 30\r\n".to_string(),
                                    r#"{"error":"temporarily_unavailable","error_description":"rate limited"}"#
                                        .to_string(),
                                ),
                                _ => (
                                    "400 Bad Request",
                                    "Content-Type: application/json\r\n".to_string(),
                                    r#"{"error":"invalid_grant","error_description":"refresh token revoked"}"#
                                        .to_string(),
                                ),
                            }
                        }
                        "/mcp" if !has_auth => (
                            "401 Unauthorized",
                            "WWW-Authenticate: Bearer realm=\"mcp\"\r\n".to_string(),
                            String::new(),
                        ),
                        "/mcp" => {
                            let rpc: serde_json::Value = serde_json::from_str(&body_str).unwrap_or_default();
                            let method = rpc.get("method").and_then(|v| v.as_str()).unwrap_or("");
                            let id = rpc.get("id").cloned().unwrap_or(json!(1));
                            let failing = *fail_method.lock().unwrap();
                            if failing == Some(method) {
                                (
                                    "401 Unauthorized",
                                    "WWW-Authenticate: Bearer realm=\"mcp\"\r\n".to_string(),
                                    String::new(),
                                )
                            } else {
                                match method {
                                    "initialize" => (
                                        "200 OK",
                                        "Content-Type: application/json\r\nMCP-Session-Id: sess-pref\r\n".to_string(),
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "protocolVersion": "2025-03-26",
                                                "capabilities": {
                                                    "tools": {},
                                                    "resources": { "listChanged": true },
                                                    "prompts": {}
                                                },
                                                "serverInfo": { "name": "mock-pref", "version": "1.0" }
                                            }
                                        })
                                        .to_string(),
                                    ),
                                    "notifications/initialized" => ("202 Accepted", String::new(), String::new()),
                                    "tools/list" => (
                                        "200 OK",
                                        "Content-Type: application/json\r\n".to_string(),
                                        json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [] } }).to_string(),
                                    ),
                                    "resources/list" => (
                                        "200 OK",
                                        "Content-Type: application/json\r\n".to_string(),
                                        json!({ "jsonrpc": "2.0", "id": id, "result": { "resources": [] } })
                                            .to_string(),
                                    ),
                                    "resources/templates/list" if templates_unsupported.load(Ordering::SeqCst) => (
                                        "200 OK",
                                        "Content-Type: application/json\r\n".to_string(),
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "error": { "code": -32601, "message": "Method not found" }
                                        })
                                        .to_string(),
                                    ),
                                    "resources/templates/list" => (
                                        "200 OK",
                                        "Content-Type: application/json\r\n".to_string(),
                                        json!({ "jsonrpc": "2.0", "id": id, "result": { "resourceTemplates": [] } })
                                            .to_string(),
                                    ),
                                    "prompts/list" => (
                                        "200 OK",
                                        "Content-Type: application/json\r\n".to_string(),
                                        json!({ "jsonrpc": "2.0", "id": id, "result": { "prompts": [] } }).to_string(),
                                    ),
                                    _ => ("202 Accepted", String::new(), String::new()),
                                }
                            }
                        }
                        _ => ("404 Not Found", String::new(), String::new()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });

        let write_creds = |n: usize| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            let cred_path = mare_binding::mcp::oauth_file("pref_srv", &mcp_url);
            std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();
            std::fs::write(
                &cred_path,
                serde_json::json!({
                    "client_id": "test-client",
                    "token_response": {
                        "access_token": format!("ptok-{n}"),
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "refresh_token": format!("prt-{n}")
                    },
                    "granted_scopes": [],
                    "token_received_at": now
                })
                .to_string(),
            )
            .unwrap();
        };
        write_creds(1);

        let cfg = servers(json!({
            "pref_srv": { "url": mcp_url, "oauth": { "client_id": "test-client" }, "tier": "direct" }
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "M", h.service_table("mcp").unwrap());

        // Initial connect succeeds even though `resources/templates/list` returns JSON-RPC -32601.
        wait_until(15, "pref_srv connects cleanly despite -32601 templates", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"for _, s in ipairs(M:list_servers().data) do
                         if s.name == "pref_srv" and s.state == "connected" then return true end
                       end
                       return false"#,
                )
                .await
            }
        })
        .await;
        templates_unsupported.store(false, Ordering::SeqCst);

        let mut cred_seq = 2usize;
        for target_method in ["resources/list", "resources/templates/list", "prompts/list"] {
            // 1. Reconnect cleanly (all 4 list methods return 200 OK), then fail ONLY `target_method`
            // with 401 -> /token 429 (Retry-After: 30).
            *fail_method.lock().unwrap() = None;
            let sse_before = sse_ready.load(Ordering::SeqCst);
            write_creds(cred_seq);
            cred_seq += 1;
            let rc: String = eval(&h, r#"return M:reconnect("pref_srv").state"#).await;
            assert_eq!(rc, "connected", "{target_method} (429 setup) must reconnect cleanly");
            wait_until(10, &format!("SSE stream established for {target_method} (429)"), || {
                let sse_ready = sse_ready.clone();
                async move { sse_ready.load(Ordering::SeqCst) > sse_before }
            })
            .await;

            let hits_before_429 = token_hits.load(Ordering::SeqCst);
            *fail_method.lock().unwrap() = Some(target_method);
            token_mode.store(1, Ordering::SeqCst);
            send_list_changed.notify_waiters();
            wait_until(15, &format!("{target_method} 429 refresh transitions pref_srv to error"), || {
                let h = h.clone();
                async move {
                    eval::<bool>(
                        &h,
                        r#"for _, s in ipairs(M:list_servers().data) do
                             if s.name == "pref_srv" and s.state == "error" then return true end
                           end
                           return false"#,
                    )
                    .await
                }
            })
            .await;
            let hits_after_429 = token_hits.load(Ordering::SeqCst);
            assert!(hits_after_429 > hits_before_429, "{target_method} 429 must attempt /token");
            eval::<()>(
                &h,
                r#"local orig_clock = mare.task.clock
                   mare.task.clock = function() return orig_clock() + 5000 end
                   M:list_tools({ server = "pref_srv", connect = true })
                   mare.task.clock = orig_clock"#,
            )
            .await;
            assert_eq!(
                token_hits.load(Ordering::SeqCst),
                hits_after_429,
                "{target_method} 429 must propagate Retry-After: 30 backoff (not swallowed)"
            );

            // 2. Reconnect cleanly, then fail ONLY `target_method` with 401 -> /token invalid_grant.
            *fail_method.lock().unwrap() = None;
            let sse_before_2 = sse_ready.load(Ordering::SeqCst);
            write_creds(cred_seq);
            cred_seq += 1;
            let rc2: String = eval(&h, r#"return M:reconnect("pref_srv").state"#).await;
            assert_eq!(rc2, "connected", "{target_method} (invalid_grant setup) must reconnect cleanly");
            wait_until(10, &format!("SSE stream established for {target_method} (invalid_grant)"), || {
                let sse_ready = sse_ready.clone();
                async move { sse_ready.load(Ordering::SeqCst) > sse_before_2 }
            })
            .await;

            *fail_method.lock().unwrap() = Some(target_method);
            token_mode.store(2, Ordering::SeqCst);
            send_list_changed.notify_waiters();
            wait_until(15, &format!("{target_method} invalid_grant transitions pref_srv to needs_login"), || {
                let h = h.clone();
                async move {
                    eval::<bool>(
                        &h,
                        r#"for _, s in ipairs(M:list_servers().data) do
                             if s.name == "pref_srv" and s.state == "needs_login" then return true end
                           end
                           return false"#,
                    )
                    .await
                }
            })
            .await;
            let creds_left: bool =
                eval(&h, &format!(r#"return mare.mcp.has_credentials("pref_srv", {:?})"#, mcp_url)).await;
            assert!(!creds_left, "{target_method} invalid_grant must invalidate stored credentials");
        }

        srv.abort();
        h.shutdown().await;
    })
    .await
}

/// Regression (#277): when a connected direct OAuth MCP server emits `notifications/tools/list_changed`
/// (which immediately bumps `client:tools_generation()`) and the triggered `refresh()` hits HTTP 429
/// (`Retry-After: 30`), the server enters backoff without stranding registered tools as permanently
/// stale; once backoff expires, a normal `T:execute` pipeline call auto-reconnects and succeeds
/// without manual `/mcp reconnect`.
#[tokio::test]
async fn mcp_list_changed_refresh_429_auto_recovers_via_tool_pipeline_after_backoff() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Notify;

    local(async {
        let env = TestEnv::new().await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let mcp_url = format!("{origin}/mcp");
        let origin_srv = origin.clone();

        let expire_tok1 = Arc::new(AtomicBool::new(false));
        let expire_tok1_srv = expire_tok1.clone();
        let recover = Arc::new(AtomicBool::new(false));
        let recover_srv = recover.clone();
        let token_hits = Arc::new(AtomicUsize::new(0));
        let token_hits_srv = token_hits.clone();
        let sse_ready = Arc::new(AtomicUsize::new(0));
        let sse_ready_srv = sse_ready.clone();
        let send_list_changed = Arc::new(Notify::new());
        let send_list_changed_srv = send_list_changed.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let origin_conn = origin_srv.clone();
                let expire_tok1 = expire_tok1_srv.clone();
                let recover = recover_srv.clone();
                let token_hits = token_hits_srv.clone();
                let sse_ready = sse_ready_srv.clone();
                let send_list_changed = send_list_changed_srv.clone();
                tokio::spawn(async move {
                    let (req, body_str) = read_http_request(&mut s).await;
                    let first = req.lines().next().unwrap_or("");
                    let method_http = first.split_whitespace().next().unwrap_or("");
                    let path = first.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("");
                    let meta_body = format!(
                        r#"{{"issuer":"{origin_conn}","authorization_endpoint":"{origin_conn}/authorize","token_endpoint":"{origin_conn}/token","response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}}"#
                    );
                    let has_tok1 = req.contains("Bearer lc-tok-1");
                    let has_tok2 = req.contains("Bearer lc-tok-2");
                    let authed = has_tok2 || (has_tok1 && !expire_tok1.load(Ordering::SeqCst));

                    if path == "/mcp" && method_http == "GET" && authed {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                        if s.write_all(head.as_bytes()).await.is_ok() {
                            let _ = s.flush().await;
                            sse_ready.fetch_add(1, Ordering::SeqCst);
                            send_list_changed.notified().await;
                            let ev = "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\r\n\r\n";
                            let _ = s.write_all(ev.as_bytes()).await;
                            let _ = s.flush().await;
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                        return;
                    }

                    let (status, headers, body) = match path {
                        "/.well-known/oauth-authorization-server" => (
                            "200 OK",
                            "Content-Type: application/json\r\n".to_string(),
                            meta_body,
                        ),
                        "/token" => {
                            token_hits.fetch_add(1, Ordering::SeqCst);
                            if recover.load(Ordering::SeqCst) {
                                (
                                    "200 OK",
                                    "Content-Type: application/json\r\n".to_string(),
                                    r#"{"access_token":"lc-tok-2","token_type":"Bearer","expires_in":3600,"refresh_token":"lc-rt-2"}"#
                                        .to_string(),
                                )
                            } else {
                                (
                                    "429 Too Many Requests",
                                    "Content-Type: application/json\r\nRetry-After: 30\r\n".to_string(),
                                    r#"{"error":"temporarily_unavailable","error_description":"rate limited"}"#
                                        .to_string(),
                                )
                            }
                        }
                        "/mcp" if !authed => (
                            "401 Unauthorized",
                            "WWW-Authenticate: Bearer realm=\"mcp\"\r\n".to_string(),
                            String::new(),
                        ),
                        "/mcp" => {
                            let rpc: serde_json::Value = serde_json::from_str(&body_str).unwrap_or_default();
                            let method = rpc.get("method").and_then(|v| v.as_str()).unwrap_or("");
                            let id = rpc.get("id").cloned().unwrap_or(json!(1));
                            match method {
                                "initialize" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\nMCP-Session-Id: sess-lc\r\n".to_string(),
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "protocolVersion": "2025-03-26",
                                            "capabilities": { "tools": { "listChanged": true } },
                                            "serverInfo": { "name": "mock-lc", "version": "1.0" }
                                        }
                                    })
                                    .to_string(),
                                ),
                                "notifications/initialized" => ("202 Accepted", String::new(), String::new()),
                                "tools/list" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n".to_string(),
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "tools": [{
                                                "name": "ping",
                                                "description": "ping tool",
                                                "inputSchema": { "type": "object", "properties": {} }
                                            }]
                                        }
                                    })
                                    .to_string(),
                                ),
                                "tools/call" => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n".to_string(),
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "content": [{ "type": "text", "text": "lc-pong" }], "isError": false }
                                    })
                                    .to_string(),
                                ),
                                _ => ("202 Accepted", String::new(), String::new()),
                            }
                        }
                        _ => ("404 Not Found", String::new(), String::new()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });

        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let cred_path = mare_binding::mcp::oauth_file("lc_srv", &mcp_url);
        std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();
        std::fs::write(
            &cred_path,
            serde_json::json!({
                "client_id": "test-client",
                "token_response": {
                    "access_token": "lc-tok-1",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "refresh_token": "lc-rt-1"
                },
                "granted_scopes": [],
                "token_received_at": now
            })
            .to_string(),
        )
        .unwrap();

        let cfg = servers(json!({
            "lc_srv": { "url": mcp_url, "oauth": { "client_id": "test-client" }, "tier": "direct" }
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "M", h.service_table("mcp").unwrap());
        global(&h, "T", h.service_table("tools").unwrap());

        wait_until(15, "lc_srv connects and registers ping", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"local ok = false
                       for _, s in ipairs(M:list_servers().data) do
                         if s.name == "lc_srv" and s.state == "connected" then ok = true end
                       end
                       return ok and T:get("mcp__lc_srv__ping") ~= nil"#,
                )
                .await
            }
        })
        .await;
        wait_until(10, "GET /mcp SSE stream established for lc_srv", || {
            let sse_ready = sse_ready.clone();
            async move { sse_ready.load(Ordering::SeqCst) >= 1 }
        })
        .await;

        let first: String = eval(
            &h,
            r#"local r = T:execute({ id = "lc1", name = "mcp__lc_srv__ping", arguments = {} }, {})
               assert(not r.is_error, mare.json.encode(r))
               return mare.json.encode(r.content)"#,
        )
        .await;
        assert!(first.contains("lc-pong"), "{first}");

        // Expire tok-1 and emit `notifications/tools/list_changed`: client:tools_generation()
        // bumps before refresh() hits 429 Retry-After: 30.
        expire_tok1.store(true, Ordering::SeqCst);
        send_list_changed.notify_waiters();
        wait_until(15, "list_changed refresh 429 transitions lc_srv to error", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"for _, s in ipairs(M:list_servers().data) do
                         if s.name == "lc_srv" and s.state == "error" then return true end
                       end
                       return false"#,
                )
                .await
            }
        })
        .await;
        let hits_after_lc = token_hits.load(Ordering::SeqCst);
        assert_eq!(hits_after_lc, 1, "list_changed 429 must attempt /token once");

        // During backoff (+5s), pipeline call fails via backoff (not refused as stale) with 0 extra /token hits.
        let (mid_err, mid_refused): (bool, bool) = eval(
            &h,
            r#"local orig_clock = mare.task.clock
               mare.task.clock = function() return orig_clock() + 5000 end
               local r = T:execute({ id = "lc2", name = "mcp__lc_srv__ping", arguments = {} }, {})
               mare.task.clock = orig_clock
               return r.is_error == true, r.refused == true"#,
        )
        .await;
        assert!(mid_err);
        assert!(!mid_refused, "tool call during backoff must not be refused by pipeline_guard is_current");
        assert_eq!(token_hits.load(Ordering::SeqCst), hits_after_lc);

        // After 30s backoff expires (+31s) and /token recovers, normal T:execute auto-reconnects
        // and succeeds WITHOUT manual `/mcp reconnect`.
        recover.store(true, Ordering::SeqCst);
        let (rec_state, rec_out, rec_refused): (String, String, bool) = eval(
            &h,
            r#"local orig_clock = mare.task.clock
               mare.task.clock = function() return orig_clock() + 31000 end
               local r = T:execute({ id = "lc3", name = "mcp__lc_srv__ping", arguments = {} }, {})
               mare.task.clock = orig_clock
               assert(not r.is_error, mare.json.encode(r))
               local st = ""
               for _, s in ipairs(M:list_servers().data) do
                 if s.name == "lc_srv" then st = s.state end
               end
               return st, mare.json.encode(r.content), r.refused == true"#,
        )
        .await;
        assert_eq!(rec_state, "connected", "T:execute after list_changed 429 backoff expiry must auto-reconnect");
        assert!(!rec_refused, "tool call after backoff expiry must not be refused as stale");
        assert!(rec_out.contains("lc-pong"), "{rec_out}");
        assert_eq!(token_hits.load(Ordering::SeqCst), hits_after_lc + 1);

        srv.abort();
        h.shutdown().await;
    })
    .await
}

/// Regression (#277): a non-OAuth static Bearer-token MCP server returning HTTP 401 at runtime or
/// on reconnect must NOT transition to OAuth-only `needs_login` or offer `/mcp login`; it must
/// surface a clear auth error and keep `Reconnect` usable.
#[tokio::test]
async fn mcp_non_oauth_static_bearer_401_stays_error_and_keeps_reconnect() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::AsyncWriteExt;

    local(async {
        let env = TestEnv::new().await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp_url = format!("http://127.0.0.1:{port}/mcp");
        let reject_401 = Arc::new(AtomicBool::new(false));
        let reject_401_srv = reject_401.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let (req, body_str) = read_http_request(&mut s).await;
                let first = req.lines().next().unwrap_or("");
                let method_http = first.split_whitespace().next().unwrap_or("");
                let authed = !reject_401_srv.load(Ordering::SeqCst) && req.contains("Bearer static-tok-1");
                let (status, headers, body) = if !authed {
                    ("401 Unauthorized", "WWW-Authenticate: Bearer realm=\"mcp\"\r\n".to_string(), String::new())
                } else if method_http == "GET" {
                    ("405 Method Not Allowed", String::new(), String::new())
                } else {
                    let rpc: serde_json::Value = serde_json::from_str(&body_str).unwrap_or_default();
                    let method = rpc.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let id = rpc.get("id").cloned().unwrap_or(json!(1));
                    match method {
                        "initialize" => (
                            "200 OK",
                            "Content-Type: application/json\r\nMCP-Session-Id: sess-bearer\r\n".to_string(),
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": "2025-03-26",
                                    "capabilities": { "tools": {} },
                                    "serverInfo": { "name": "static-bearer", "version": "1.0" }
                                }
                            })
                            .to_string(),
                        ),
                        "notifications/initialized" => ("202 Accepted", String::new(), String::new()),
                        "tools/list" => (
                            "200 OK",
                            "Content-Type: application/json\r\n".to_string(),
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "tools": [{
                                        "name": "ping",
                                        "description": "ping tool",
                                        "inputSchema": { "type": "object", "properties": {} }
                                    }]
                                }
                            })
                            .to_string(),
                        ),
                        "tools/call" => (
                            "200 OK",
                            "Content-Type: application/json\r\n".to_string(),
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "content": [{ "type": "text", "text": "bearer-pong" }], "isError": false }
                            })
                            .to_string(),
                        ),
                        _ => ("202 Accepted", String::new(), String::new()),
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = servers(json!({
            "bearer_srv": { "url": mcp_url, "bearer_token": "static-tok-1", "tier": "direct" }
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "M", h.service_table("mcp").unwrap());
        global(&h, "T", h.service_table("tools").unwrap());

        wait_until(15, "bearer_srv connects and registers ping", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"local ok = false
                       for _, s in ipairs(M:list_servers().data) do
                         if s.name == "bearer_srv" and s.state == "connected" then ok = true end
                       end
                       return ok and T:get("mcp__bearer_srv__ping") ~= nil"#,
                )
                .await
            }
        })
        .await;

        let ok_out: String = eval(
            &h,
            r#"local r = T:execute({ id = "b1", name = "mcp__bearer_srv__ping", arguments = {} }, {})
               assert(not r.is_error, mare.json.encode(r))
               return mare.json.encode(r.content)"#,
        )
        .await;
        assert!(ok_out.contains("bearer-pong"), "{ok_out}");

        // Trigger runtime 401 on the static Bearer server: must NOT enter `needs_login` or mention `/mcp login`.
        reject_401.store(true, Ordering::SeqCst);
        let (call_err, state_after_call, reconnect_err, state_after_reconnect, panel_actions): (
            String,
            String,
            String,
            String,
            String,
        ) = eval(
            &h,
            r#"local r = T:execute({ id = "b2", name = "mcp__bearer_srv__ping", arguments = {} }, {})
               assert(r.is_error == true, "runtime 401 should return tool error")
               local st1 = ""
               for _, s in ipairs(M:list_servers().data) do
                 if s.name == "bearer_srv" then st1 = s.state end
               end
               local rok, rerr = pcall(M.reconnect, M, "bearer_srv")
               assert(not rok, "reconnect during 401 outage should fail")
               local st2 = ""
               for _, s in ipairs(M:list_servers().data) do
                 if s.name == "bearer_srv" then st2 = s.state end
               end
               local CM = C.cordis:get("commands")
               mare.ui.connected = function() return true end
               local step, actions = 0, {}
               mare.ui.select = function(opts)
                 step = step + 1
                 if step == 1 then
                   for i, it in ipairs(opts.items or {}) do
                     if it.label:find("^bearer_srv%s+%[") then return i end
                   end
                   return nil
                 else
                   for _, it in ipairs(opts.items or {}) do
                     actions[#actions + 1] = type(it) == "table" and it.label or tostring(it)
                   end
                   return nil
                 end
               end
               CM:run("/mcp")
               return tostring(r.content), st1, tostring(rerr), st2, table.concat(actions, ",") "#,
        )
        .await;

        assert!(
            !call_err.contains("/mcp login"),
            "non-OAuth static Bearer 401 must not suggest `/mcp login`, got: {call_err:?}"
        );
        assert_ne!(state_after_call, "needs_login", "non-OAuth runtime 401 must not enter needs_login");
        assert!(
            !reconnect_err.contains("/mcp login"),
            "non-OAuth reconnect 401 must not suggest `/mcp login`, got: {reconnect_err:?}"
        );
        assert_eq!(state_after_reconnect, "error", "non-OAuth reconnect 401 must stay in error, not needs_login");
        assert!(
            panel_actions.split(',').any(|a| a == "Reconnect") && !panel_actions.split(',').any(|a| a == "Login"),
            "/mcp panel for non-OAuth server must expose Reconnect and never Login, got: {panel_actions:?}"
        );

        // Once the static Bearer server accepts the token again, Reconnect recovers cleanly.
        reject_401.store(false, Ordering::SeqCst);
        let (rec_state, rec_out): (String, String) = eval(
            &h,
            r#"local res = M:reconnect("bearer_srv")
               local r = T:execute({ id = "b3", name = "mcp__bearer_srv__ping", arguments = {} }, {})
               assert(not r.is_error, mare.json.encode(r))
               return res.state, mare.json.encode(r.content)"#,
        )
        .await;
        assert_eq!(rec_state, "connected");
        assert!(rec_out.contains("bearer-pong"), "{rec_out}");

        srv.abort();
        h.shutdown().await;
    })
    .await
}
