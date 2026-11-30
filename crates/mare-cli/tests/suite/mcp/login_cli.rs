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

/// Regression (#277): when a stored refresh token is definitively rejected (`invalid_grant`),
/// the rejected credentials are invalidated, the server transitions to `needs_login`, and
/// `/mcp` exposes a Login action.
#[tokio::test]
async fn repro_277_mcp_rejected_refresh_token_transitions_to_needs_login_and_exposes_login_action() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
                let first = req.lines().next().unwrap_or("");
                let path = first.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("");
                let body_str = header_end.and_then(|e| req.get(e..)).unwrap_or("");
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
                            let rpc: serde_json::Value = serde_json::from_str(body_str).unwrap_or_default();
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

        let (state, creds_kept, panel_actions): (String, bool, String) = eval(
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
                   -- Trigger an implicit connect via list_tools({{connect = true}}): backoff must suppress /token.
                   M:list_tools({{ server = "throttle_srv", connect = true }})
                   return st, has_creds, table.concat(actions, ",") "#,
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
            token_hits.load(Ordering::SeqCst),
            hits_after_initial,
            "implicit reconnect during refresh backoff must not hit /token again"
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
        assert_eq!(token_hits.load(Ordering::SeqCst), hits_after_initial + 1);

        srv.abort();
        h.shutdown().await;
    })
    .await
}
