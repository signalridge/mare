use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;
use futures_util::{SinkExt, StreamExt};
use mlua::ObjectLike;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message as ClientWsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

fn setup_lua() -> Lua {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    crate::task::install(&lua, &mare).unwrap();
    crate::http::install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua
}

async fn start_with_token_path(lua: &Lua, opts_expr: &str, token_path: PathBuf) -> mlua::AnyUserData {
    let opts: mlua::Table = lua.load(opts_expr).eval().unwrap();
    let mv = super::serve_with_token_path(lua.clone(), opts, token_path).await.unwrap();
    match mv.into_iter().next().unwrap() {
        mlua::Value::UserData(ud) => ud,
        other => panic!("expected HttpServer userdata, got {other:?}"),
    }
}

async fn start_server(lua: &Lua, opts_expr: &str) -> mlua::AnyUserData {
    let opts: mlua::Table = lua.load(opts_expr).eval().unwrap();
    let mv = super::serve(lua.clone(), opts).await.unwrap();
    match mv.into_iter().next().unwrap() {
        mlua::Value::UserData(ud) => ud,
        other => panic!("expected HttpServer userdata, got {other:?}"),
    }
}

#[tokio::test]
async fn origin_and_sec_fetch_site_fence_blocks_cross_site_http_and_ws() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        token = "secret-tok",
                        allowed_origins = { "https://trusted.example" },
                        handler = function(req)
                            if req.path == "/ws" then
                                local ws = req:upgrade()
                                if ws then
                                    ws:send("ok")
                                    ws:close()
                                end
                                return nil
                            end
                            return { status = 200, body = "ok" }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let client = reqwest::Client::new();

            // 1. Sec-Fetch-Site: cross-site is rejected even with valid token & matching Origin.
            let resp = client
                .get(format!("http://{addr}/"))
                .header("authorization", "Bearer secret-tok")
                .header("origin", format!("http://{addr}"))
                .header("sec-fetch-site", "cross-site")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 403);

            // 2. Mismatched Origin is rejected.
            let resp = client
                .get(format!("http://{addr}/"))
                .header("authorization", "Bearer secret-tok")
                .header("origin", "http://evil.example")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 403);

            // 3. Opaque Origin: null is rejected.
            let resp = client
                .get(format!("http://{addr}/"))
                .header("authorization", "Bearer secret-tok")
                .header("origin", "null")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 403);

            // 4. Same-authority Origin succeeds.
            let resp = client
                .get(format!("http://{addr}/"))
                .header("authorization", "Bearer secret-tok")
                .header("origin", format!("http://{addr}"))
                .header("sec-fetch-site", "same-origin")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);

            // 5. Explicitly allowed_origins succeeds.
            let resp = client
                .get(format!("http://{addr}/"))
                .header("authorization", "Bearer secret-tok")
                .header("origin", "https://trusted.example")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);

            // 6. Cross-site WebSocket upgrade is rejected with 403.
            let mut ws_req = format!("ws://{addr}/ws?token=secret-tok").into_client_request().unwrap();
            ws_req.headers_mut().insert("origin", "http://evil.example".parse().unwrap());
            let err = tokio_tungstenite::connect_async(ws_req).await.unwrap_err();
            match err {
                tokio_tungstenite::tungstenite::Error::Http(r) => assert_eq!(r.status(), 403),
                other => panic!("expected HTTP 403, got {other:?}"),
            }

            // 7. Sec-Fetch-Site: cross-site WebSocket upgrade is rejected with 403.
            let mut ws_req = format!("ws://{addr}/ws?token=secret-tok").into_client_request().unwrap();
            ws_req.headers_mut().insert("sec-fetch-site", "cross-site".parse().unwrap());
            let err = tokio_tungstenite::connect_async(ws_req).await.unwrap_err();
            match err {
                tokio_tungstenite::tungstenite::Error::Http(r) => assert_eq!(r.status(), 403),
                other => panic!("expected HTTP 403, got {other:?}"),
            }

            // 8. Same-authority WebSocket upgrade succeeds.
            let mut ws_req = format!("ws://{addr}/ws?token=secret-tok").into_client_request().unwrap();
            ws_req.headers_mut().insert("origin", format!("http://{addr}").parse().unwrap());
            let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
            assert_eq!(ws.next().await.unwrap().unwrap(), ClientWsMsg::Text("ok".into()));

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn runtime_token_persisted_0600_cookie_exchange_and_immediate_rotation() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let token_path = dir.path().join("host").join("token");
            let lua = setup_lua();

            // Empty string or boolean true token must be rejected.
            let empty_res: mlua::Value = lua
                .load(r#"local s, e = mare.http.serve { token = "", handler = function() return nil end }; return e"#)
                .eval_async()
                .await
                .unwrap();
            assert!(empty_res.as_string().is_some());
            let true_res: mlua::Value = lua
                .load(r#"local s, e = mare.http.serve { token = true, handler = function() return nil end }; return e"#)
                .eval_async()
                .await
                .unwrap();
            assert!(true_res.as_string().is_some());

            // Start server with omitted `token`: creates 0600 32-byte base64url runtime token file.
            // On backends without fs_host_protect (e.g. Landlock-only, Windows default tier),
            // explicitly accept the gap here; strict refusal is tested separately in
            // `http_serve_enforces_fs_host_protect_strictly_unless_accepted`.
            let opts_expr = if crate::ossandbox::protected::host_protect_available() {
                r#"{ handler = function(req) return { status = 200, body = req.path .. ":" .. (req.query.k or "") } end }"#
            } else {
                r#"{ accept_partial = { "fs_host_protect" }, handler = function(req) return { status = 200, body = req.path .. ":" .. (req.query.k or "") } end }"#
            };
            let srv = start_with_token_path(&lua, opts_expr, token_path.clone()).await;
            let addr: String = srv.call_method("addr", ()).unwrap();
            let tok1 = std::fs::read_to_string(&token_path).unwrap();
            assert_eq!(tok1.len(), 43, "32 bytes base64url unpadded should be 43 chars");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
                let dir_mode = std::fs::metadata(token_path.parent().unwrap()).unwrap().permissions().mode() & 0o777;
                assert_eq!(dir_mode, 0o700);
            }

            let no_redirect = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

            // Unauthenticated request gets 401.
            let resp = no_redirect.get(format!("http://{addr}/app")).send().await.unwrap();
            assert_eq!(resp.status(), 401);

            // Browser ?token= exchange returns 303, strips token from Location, sets HttpOnly SameSite=Strict cookie.
            let resp =
                no_redirect.get(format!("http://{addr}/app?k=v&token={tok1}")).send().await.unwrap();
            assert_eq!(resp.status(), 303);
            assert_eq!(resp.headers().get("location").unwrap().to_str().unwrap(), "/app?k=v");
            assert_eq!(resp.headers().get("cache-control").unwrap().to_str().unwrap(), "no-store");
            assert_eq!(resp.headers().get("referrer-policy").unwrap().to_str().unwrap(), "no-referrer");
            let set_cookie = resp.headers().get("set-cookie").unwrap().to_str().unwrap().to_string();
            let port = addr.rsplit(':').next().unwrap();
            let expected_prefix = format!("mare_session_{port}_");
            assert!(set_cookie.starts_with(&expected_prefix), "{set_cookie}");
            assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
            assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");
            let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

            // Cookie authenticates subsequent requests.
            let resp = no_redirect
                .get(format!("http://{addr}/app?k=v"))
                .header("cookie", &cookie_pair)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "/app:v");

            // Valid cookie + ?token= in GET URL still redirects (303) to strip ?token= while preserving other params.
            let resp = no_redirect
                .get(format!("http://{addr}/app?k=v&token={tok1}"))
                .header("cookie", &cookie_pair)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 303);
            assert_eq!(resp.headers().get("location").unwrap().to_str().unwrap(), "/app?k=v");
            assert_eq!(resp.headers().get("cache-control").unwrap().to_str().unwrap(), "no-store");
            assert_eq!(resp.headers().get("referrer-policy").unwrap().to_str().unwrap(), "no-referrer");
            assert!(resp.headers().get("set-cookie").is_none());

            // Valid cookie + ?token= alone strips query string completely.
            let resp = no_redirect
                .get(format!("http://{addr}/app?token={tok1}"))
                .header("cookie", &cookie_pair)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 303);
            assert_eq!(resp.headers().get("location").unwrap().to_str().unwrap(), "/app");
            assert_eq!(resp.headers().get("cache-control").unwrap().to_str().unwrap(), "no-store");
            assert_eq!(resp.headers().get("referrer-policy").unwrap().to_str().unwrap(), "no-referrer");

            // Restarting server reuses the same persisted token.
            srv.call_async_method::<()>("close", ()).await.unwrap();
            let srv2 = start_with_token_path(
                &lua,
                r#"{ handler = function(req) return { status = 200, body = "reused" } end }"#,
                token_path.clone(),
            )
            .await;
            let addr2: String = srv2.call_method("addr", ()).unwrap();
            let resp = no_redirect
                .get(format!("http://{addr2}/"))
                .header("authorization", format!("Bearer {tok1}"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);

            // Obtain a session cookie on srv2, then rotate the token on disk.
            let resp = no_redirect.get(format!("http://{addr2}/?token={tok1}")).send().await.unwrap();
            assert_eq!(resp.status(), 303);
            let cookie2 = resp.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();

            let tok2 = rotate_host_token_at(&token_path).unwrap();
            assert_ne!(tok1, tok2);

            // Old token AND old session cookie are immediately invalid on srv2!
            let resp = no_redirect
                .get(format!("http://{addr2}/"))
                .header("authorization", format!("Bearer {tok1}"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 401);

            let resp = no_redirect
                .get(format!("http://{addr2}/"))
                .header("cookie", &cookie2)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 401);

            // New token works immediately.
            let resp = no_redirect
                .get(format!("http://{addr2}/"))
                .header("authorization", format!("Bearer {tok2}"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "reused");

            srv2.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[derive(Clone, Default)]
struct CaptureSubscriber(Arc<Mutex<Vec<String>>>);

impl tracing::field::Visit for CaptureSubscriber {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.lock().unwrap().push(format!("{}={value:?}", field.name()));
    }
}

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = self.clone();
        event.record(&mut visitor);
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

#[tokio::test]
async fn auth_rate_limiting_and_audit_log_never_leak_token() {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let subscriber = CaptureSubscriber(buf.clone());
    let _guard = tracing::subscriber::set_default(subscriber);

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let secret = "super-secret-audit-token-xyz123";
            let srv: mlua::AnyUserData = lua
                .load(format!(
                    r#"
                    return mare.http.serve {{
                        token = "{secret}",
                        handler = function() return {{ status = 200, body = "ok" }} end
                    }}
                "#
                ))
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

            // Valid request succeeds first.
            let resp = client.get(format!("http://{addr}/hello?token={secret}")).send().await.unwrap();
            assert_eq!(resp.status(), 303);

            // 5 consecutive failures -> 401, 6th -> 429 Too Many Requests with Retry-After.
            for _ in 0..5 {
                let r = client
                    .get(format!("http://{addr}/hello?token=wrong-attempt"))
                    .header("authorization", "Bearer wrong-attempt")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), 401);
            }
            let limited = client
                .get(format!("http://{addr}/hello"))
                .header("authorization", format!("Bearer {secret}"))
                .send()
                .await
                .unwrap();
            assert_eq!(limited.status(), 429);
            assert!(limited.headers().contains_key("retry-after"));

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;

    let logs = buf.lock().unwrap().join("\n");
    assert!(logs.contains("http auth succeeded"), "expected audit success log: {logs}");
    assert!(logs.contains("http auth failed"), "expected audit failure log: {logs}");
    assert!(logs.contains("http auth rate limited"), "expected rate limit log: {logs}");
    assert!(!logs.contains("super-secret-audit-token-xyz123"), "token leaked in logs: {logs}");
    assert!(!logs.contains("wrong-attempt"), "query token leaked in logs: {logs}");
}

#[tokio::test]
async fn header_read_timeout_drops_slowloris_and_frees_connection_slot() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        token = false,
                        max_connections = 1,
                        header_read_timeout_ms = 50,
                        handler = function() return { status = 200, body = "ok" } end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();
            let addr: String = srv.call_method("addr", ()).unwrap();

            // Slowloris client sends partial header and never finishes.
            let mut slow = tokio::net::TcpStream::connect(&addr).await.unwrap();
            slow.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n").await.unwrap();
            slow.flush().await.unwrap();

            // Wait for server to close slowloris connection due to header_read_timeout.
            let mut tmp = [0u8; 64];
            let read_res = tokio::time::timeout(Duration::from_secs(2), slow.read(&mut tmp)).await.unwrap();
            assert!(matches!(read_res, Ok(0) | Err(_)), "expected slowloris socket closed, got {read_res:?}");
            drop(slow);

            // Connection slot is now free for a normal client.
            let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn websocket_message_and_frame_size_limits_are_enforced() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        token = false,
                        ws_max_message_bytes = 256,
                        ws_max_frame_bytes = 128,
                        handler = function(req)
                            local ws = req:upgrade()
                            if not ws then return nil end
                            while true do
                                local msg, reason = ws:recv()
                                if not msg then break end
                                ws:send(msg)
                            end
                            return nil
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();
            let addr: String = srv.call_method("addr", ()).unwrap();

            // 1. Frame within limit (100 bytes <= 128) succeeds.
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            ws.send(ClientWsMsg::Text("a".repeat(100).into())).await.unwrap();
            assert_eq!(ws.next().await.unwrap().unwrap(), ClientWsMsg::Text("a".repeat(100).into()));
            let _ = ws.close(None).await;

            // 2. Single frame exceeding ws_max_frame_bytes (200 > 128) is rejected.
            let (mut ws2, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            ws2.send(ClientWsMsg::Text("b".repeat(200).into())).await.unwrap();
            let next = tokio::time::timeout(Duration::from_secs(2), ws2.next()).await.unwrap();
            assert!(
                matches!(next, None | Some(Err(_)) | Some(Ok(ClientWsMsg::Close(_)))),
                "expected oversized frame to close ws, got {next:?}"
            );

            // 3. Fragmented message: 3 frames of 100 bytes each (300 > ws_max_message_bytes 256) is rejected.
            use tokio_tungstenite::tungstenite::protocol::frame::{
                Frame,
                coding::{Data, OpCode},
            };
            let (mut ws3, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            ws3.send(ClientWsMsg::Frame(Frame::message(vec![b'c'; 100], OpCode::Data(Data::Text), false)))
                .await
                .unwrap();
            ws3.send(ClientWsMsg::Frame(Frame::message(vec![b'c'; 100], OpCode::Data(Data::Continue), false)))
                .await
                .unwrap();
            ws3.send(ClientWsMsg::Frame(Frame::message(vec![b'c'; 100], OpCode::Data(Data::Continue), true)))
                .await
                .unwrap();
            let next3 = tokio::time::timeout(Duration::from_secs(2), ws3.next()).await.unwrap();
            assert!(
                matches!(next3, None | Some(Err(_)) | Some(Ok(ClientWsMsg::Close(_)))),
                "expected oversized fragmented message to close ws, got {next3:?}"
            );

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn accept_error_backs_off_and_continues_serving() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let hooks = Arc::new(super::ws::ServeTestHooks::default());
            hooks.inject_accept_error.store(true, Ordering::Release);
            let err_notified = hooks.on_accept_error.notified();

            let opts: mlua::Table = lua
                .load(r#"{ token = false, handler = function() return { status = 200, body = "survived" } end }"#)
                .eval()
                .unwrap();
            let mv = super::serve_with_hooks(lua.clone(), opts, hooks.clone()).await.unwrap();
            let srv = match mv.into_iter().next().unwrap() {
                mlua::Value::UserData(ud) => ud,
                other => panic!("expected HttpServer, got {other:?}"),
            };
            let addr: String = srv.call_method("addr", ()).unwrap();

            tokio::time::timeout(Duration::from_secs(2), err_notified).await.unwrap();

            // Server must still accept and serve requests after the transient accept error.
            let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "survived");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[test]
fn host_token_path_is_protected_by_sandbox_policies() {
    let lua = Lua::new();
    let spec: mlua::Table = lua.load(r#"{ level = "workspace-write" }"#).eval().unwrap();
    let policy = crate::ossandbox::Policy::from_lua(&lua, &mlua::Value::Table(spec), &std::env::current_dir().unwrap())
        .unwrap()
        .unwrap();
    let token_file = mare_shared::paths::host_token_file();

    assert!(!policy.can_read(&token_file), "sandbox policy must deny reading host token file");
    assert!(!policy.can_write(&token_file), "sandbox policy must deny writing host token file");

    let sbpl = policy.seatbelt(None);
    let token_dir = token_file.parent().unwrap();
    assert!(sbpl.contains(token_dir.to_string_lossy().as_ref()), "seatbelt profile must deny host token dir");

    let registered = crate::ossandbox::protected::host_protected();
    assert!(
        registered.iter().any(|e| e.path == token_dir && e.on_gap == crate::ossandbox::protected::GapAction::Refuse),
        "host_protected registry must include host token dir with Refuse: {registered:?}"
    );
    let win_defaults = crate::winsandbox::enhanced::default_deny_read(Path::new("/home/u"), None, None);
    assert!(
        !win_defaults.iter().any(|p| p.ends_with("mare/host") || p.ends_with(r"mare\host")),
        "host token dir must be registered in host_protected, not user default_deny_read: {win_defaults:?}"
    );
}

#[tokio::test]
async fn bearer_and_header_auth_strip_query_token_on_get() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = Lua::new();
            let srv = start_server(
                &lua,
                r#"{
                    token = "sec-tok-strip",
                    handler = function(req)
                        return { status = 200, body = req.method .. ":" .. req.path }
                    end
                }"#,
            )
            .await;
            let addr: String = srv.call_method("addr", ()).unwrap();
            let no_redirect = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

            // Bearer + GET ?token=...&k=v -> 303 stripping token, keeping k=v
            let resp = no_redirect
                .get(format!("http://{addr}/app?token=sec-tok-strip&k=v"))
                .header("authorization", "Bearer sec-tok-strip")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 303);
            assert_eq!(resp.headers().get("location").unwrap().to_str().unwrap(), "/app?k=v");
            assert_eq!(resp.headers().get("cache-control").unwrap().to_str().unwrap(), "no-store");
            assert_eq!(resp.headers().get("referrer-policy").unwrap().to_str().unwrap(), "no-referrer");
            assert!(resp.headers().get("set-cookie").is_none());

            // x-mare-token + GET ?token=...&k=v -> 303 stripping token, keeping k=v
            let resp = no_redirect
                .get(format!("http://{addr}/app?k=v&token=sec-tok-strip"))
                .header("x-mare-token", "sec-tok-strip")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 303);
            assert_eq!(resp.headers().get("location").unwrap().to_str().unwrap(), "/app?k=v");
            assert_eq!(resp.headers().get("cache-control").unwrap().to_str().unwrap(), "no-store");
            assert_eq!(resp.headers().get("referrer-policy").unwrap().to_str().unwrap(), "no-referrer");
            assert!(resp.headers().get("set-cookie").is_none());

            // Non-GET (POST) with Bearer + ?token= is not redirected
            let resp = no_redirect
                .post(format!("http://{addr}/app?token=sec-tok-strip"))
                .header("authorization", "Bearer sec-tok-strip")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "POST:/app");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn per_listener_cookie_names_do_not_collide_across_ports() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = Lua::new();
            let s1 = start_server(
                &lua,
                r#"{ token = "tok-one", handler = function() return { status = 200, body = "one" } end }"#,
            )
            .await;
            let s2 = start_server(
                &lua,
                r#"{ token = "tok-two", handler = function() return { status = 200, body = "two" } end }"#,
            )
            .await;
            let a1: String = s1.call_method("addr", ()).unwrap();
            let a2: String = s2.call_method("addr", ()).unwrap();
            let no_redirect = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

            let r1 = no_redirect.get(format!("http://{a1}/?token=tok-one")).send().await.unwrap();
            assert_eq!(r1.status(), 303);
            let c1 = r1.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();

            let r2 = no_redirect.get(format!("http://{a2}/?token=tok-two")).send().await.unwrap();
            assert_eq!(r2.status(), 303);
            let c2 = r2.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();

            assert_ne!(c1.split('=').next().unwrap(), c2.split('=').next().unwrap());
            let jar = format!("{c1}; {c2}");

            let ok1 = no_redirect.get(format!("http://{a1}/")).header("cookie", &jar).send().await.unwrap();
            assert_eq!(ok1.status(), 200);
            assert_eq!(ok1.text().await.unwrap(), "one");

            let ok2 = no_redirect.get(format!("http://{a2}/")).header("cookie", &jar).send().await.unwrap();
            assert_eq!(ok2.status(), 200);
            assert_eq!(ok2.text().await.unwrap(), "two");

            s1.call_async_method::<()>("close", ()).await.unwrap();
            s2.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

fn is_loopback_bind_unavailable_io_err(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
    ) {
        return true;
    }
    matches!(err.raw_os_error(), Some(97 | 99 | 101 | 47 | 49 | 51 | 10047 | 10049 | 10051))
}

fn is_addr_in_use_serve_err(err: &str) -> bool {
    err.starts_with("cannot listen on ")
        && (err.contains("Address already in use")
            || err.contains("in use")
            || err.contains("os error 98")
            || err.contains("os error 48")
            || err.contains("os error 10048"))
}

fn extract_serve_result(mv: mlua::MultiValue) -> Result<mlua::AnyUserData, String> {
    let mut it = mv.into_iter();
    match it.next() {
        Some(mlua::Value::UserData(ud)) => Ok(ud),
        Some(mlua::Value::Nil) => {
            let err = match it.next() {
                Some(mlua::Value::String(s)) => s.to_string_lossy(),
                other => format!("unknown serve error: {other:?}"),
            };
            Err(err)
        }
        other => Err(format!("unexpected serve return value: {other:?}")),
    }
}

#[test]
fn second_loopback_error_distinguishes_unavailable_from_startup_failure() {
    assert!(is_loopback_bind_unavailable_io_err(&std::io::Error::from(std::io::ErrorKind::AddrNotAvailable)));
    assert!(is_loopback_bind_unavailable_io_err(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)));
    assert!(!is_loopback_bind_unavailable_io_err(&std::io::Error::from(std::io::ErrorKind::AddrInUse)));
    assert!(!is_loopback_bind_unavailable_io_err(&std::io::Error::from(std::io::ErrorKind::InvalidInput)));
    assert!(is_addr_in_use_serve_err("cannot listen on 127.0.0.1:8080: Address already in use (os error 98)"));
    assert!(!is_addr_in_use_serve_err("invalid token"));
    assert!(!is_addr_in_use_serve_err("cannot listen on 127.0.0.2:0: invalid argument"));
}

#[tokio::test]
async fn listener_cookie_names_are_unique_for_same_port() {
    let mut seen = std::collections::HashSet::new();
    for _ in 0..64 {
        let name = super::next_listener_cookie_name(8080);
        assert!(name.starts_with("mare_session_8080_"), "unexpected cookie name format: {name}");
        assert!(seen.insert(name), "listener cookie name collided on same port");
    }

    // Sequential same-port listeners on 127.0.0.1 must also issue distinct cookies and reject
    // cross-listener reuse without requiring a second loopback address.
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = Lua::new();
            let no_redirect = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
            let mut last_addr_in_use = None;
            for _attempt in 0..3 {
                let s1 = start_server(
                    &lua,
                    r#"{ host = "127.0.0.1", port = 0, token = "tok-one", handler = function() return { status = 200, body = "one" } end }"#,
                )
                .await;
                let a1: String = s1.call_method("addr", ()).unwrap();
                let port: u16 = a1.rsplit(':').next().unwrap().parse().unwrap();

                let r1 = no_redirect
                    .get(format!("http://{a1}/?token=tok-one"))
                    .header("connection", "close")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r1.status(), 303);
                let c1 = r1.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();
                s1.call_async_method::<()>("close", ()).await.unwrap();

                let opts2: mlua::Table = lua
                    .load(format!(
                        r#"{{ host = "127.0.0.1", port = {port}, token = "tok-two", handler = function() return {{ status = 200, body = "two" }} end }}"#
                    ))
                    .eval()
                    .unwrap();
                let s2 = match extract_serve_result(super::serve(lua.clone(), opts2).await.unwrap()) {
                    Ok(ud) => ud,
                    Err(err) if is_addr_in_use_serve_err(&err) => {
                        last_addr_in_use = Some(err);
                        continue;
                    }
                    Err(err) => panic!("sequential same-port serve failed unexpectedly on port {port}: {err}"),
                };
                let a2: String = s2.call_method("addr", ()).unwrap();
                let r2 = no_redirect
                    .get(format!("http://{a2}/?token=tok-two"))
                    .header("connection", "close")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r2.status(), 303);
                let c2 = r2.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();
                assert_ne!(
                    c1.split('=').next().unwrap(),
                    c2.split('=').next().unwrap(),
                    "sequential same-port listeners must have distinct cookie names"
                );
                // the second listener accepts its own cookie (else rejecting c1 below proves nothing)
                let own = no_redirect
                    .get(format!("http://{a2}/"))
                    .header("cookie", &c2)
                    .header("connection", "close")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(own.status(), 200, "the second listener must accept its own cookie");
                assert_eq!(own.text().await.unwrap(), "two");
                let cross = no_redirect
                    .get(format!("http://{a2}/"))
                    .header("cookie", &c1)
                    .header("connection", "close")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(cross.status(), 401);
                s2.call_async_method::<()>("close", ()).await.unwrap();
                return;
            }
            panic!(
                "sequential same-port rebind exhausted retries due to AddrInUse: {:?}",
                last_addr_in_use
            );
        })
        .await;
}

#[tokio::test]
async fn per_listener_cookie_names_do_not_collide_on_same_port() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // Probe which second loopback address genuinely has listen capability before starting servers.
            let mut candidate_host = None;
            // MARE_TEST_NO_SECOND_LOOPBACK simulates a host without one (the skip-report check in
            // ossandbox::s8_tests drives this test through nextest that way)
            let hosts: &[&str] =
                if std::env::var_os("MARE_TEST_NO_SECOND_LOOPBACK").is_some() { &[] } else { &["::1", "127.0.0.2"] };
            for &host in hosts {
                match tokio::net::TcpListener::bind((host, 0)).await {
                    Ok(probe) => {
                        drop(probe);
                        candidate_host = Some(host);
                        break;
                    }
                    Err(err) if is_loopback_bind_unavailable_io_err(&err) => continue,
                    Err(err) => panic!("unexpected error probing second loopback {host}: {err}"),
                }
            }
            let Some(host2) = candidate_host else {
                eprintln!(
                    "SKIPPED[capability=second_loopback]: per_listener_cookie_names_do_not_collide_on_same_port \
                     (neither ::1 nor 127.0.0.2 is available to bind)"
                );
                return;
            };

            let lua = Lua::new();
            let mut last_addr_in_use = None;
            let (s1, s2) = loop {
                let s1 = start_server(
                    &lua,
                    r#"{ host = "127.0.0.1", port = 0, token = "tok-one", handler = function() return { status = 200, body = "one" } end }"#,
                )
                .await;
                let a1: String = s1.call_method("addr", ()).unwrap();
                let port: u16 = a1.rsplit(':').next().unwrap().parse().unwrap();

                let opts2: mlua::Table = lua
                    .load(format!(
                        r#"{{ host = "{host2}", port = {port}, token = "tok-two", handler = function() return {{ status = 200, body = "two" }} end }}"#
                    ))
                    .eval()
                    .unwrap();
                match extract_serve_result(super::serve(lua.clone(), opts2).await.unwrap()) {
                    Ok(s2) => break (s1, s2),
                    Err(err) if is_addr_in_use_serve_err(&err) => {
                        s1.call_async_method::<()>("close", ()).await.unwrap();
                        if last_addr_in_use.is_some() {
                            panic!("second loopback {host2}:{port} repeatedly hit AddrInUse: {err}");
                        }
                        last_addr_in_use = Some(err);
                    }
                    Err(err) => {
                        s1.call_async_method::<()>("close", ()).await.unwrap();
                        panic!("second loopback serve failed unexpectedly on {host2}:{port}: {err}");
                    }
                }
            };
            let a1: String = s1.call_method("addr", ()).unwrap();
            let a2: String = s2.call_method("addr", ()).unwrap();
            let no_redirect = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

            let r1 = no_redirect.get(format!("http://{a1}/?token=tok-one")).send().await.unwrap();
            assert_eq!(r1.status(), 303);
            let c1 = r1.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();

            let r2 = no_redirect.get(format!("http://{a2}/?token=tok-two")).send().await.unwrap();
            assert_eq!(r2.status(), 303);
            let c2 = r2.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();

            assert_ne!(
                c1.split('=').next().unwrap(),
                c2.split('=').next().unwrap(),
                "same-port listeners on different loopbacks must have distinct cookie names"
            );
            let jar = format!("{c1}; {c2}");

            // Shared browser cookie jar authenticates both listeners, while c1 alone cannot auth s2.
            let ok1 = no_redirect.get(format!("http://{a1}/")).header("cookie", &jar).send().await.unwrap();
            assert_eq!(ok1.status(), 200);
            assert_eq!(ok1.text().await.unwrap(), "one");

            let ok2 = no_redirect.get(format!("http://{a2}/")).header("cookie", &jar).send().await.unwrap();
            assert_eq!(ok2.status(), 200);
            assert_eq!(ok2.text().await.unwrap(), "two");

            let cross = no_redirect.get(format!("http://{a2}/")).header("cookie", &c1).send().await.unwrap();
            assert_eq!(cross.status(), 401);

            s1.call_async_method::<()>("close", ()).await.unwrap();
            s2.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn runtime_token_rejects_empty_truncated_and_inflight_corruption() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let token_path = dir.path().join("host").join("token");
            std::fs::create_dir_all(token_path.parent().unwrap()).unwrap();

            // 1. Empty token file must be rejected.
            std::fs::write(&token_path, "").unwrap();
            assert!(ensure_host_token_at(&token_path).is_err(), "empty token file must fail");

            // 2. Truncated / non-canonical token file must be rejected.
            std::fs::write(&token_path, "too-short").unwrap();
            assert!(ensure_host_token_at(&token_path).is_err(), "truncated token file must fail");

            // Remove corrupt file and start real server with valid runtime token.
            std::fs::remove_file(&token_path).unwrap();
            let lua = setup_lua();
            let opts_expr = if crate::ossandbox::protected::host_protect_available() {
                r#"{ handler = function() return { status = 200, body = "ok" } end }"#
            } else {
                r#"{ accept_partial = { "fs_host_protect" }, handler = function() return { status = 200, body = "ok" } end }"#
            };
            let srv = start_with_token_path(&lua, opts_expr, token_path.clone()).await;
            let addr: String = srv.call_method("addr", ()).unwrap();
            let tok1 = std::fs::read_to_string(&token_path).unwrap();
            let no_redirect = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

            let r_cookie = no_redirect.get(format!("http://{addr}/?token={tok1}")).send().await.unwrap();
            assert_eq!(r_cookie.status(), 303);
            let cookie =
                r_cookie.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();

            // 3. In-flight corruption (truncated / empty): old token, corrupt token, and old cookie all fail closed.
            std::fs::write(&token_path, "corrupt").unwrap();
            assert_eq!(
                no_redirect
                    .get(format!("http://{addr}/"))
                    .header("authorization", format!("Bearer {tok1}"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                401
            );
            assert_eq!(
                no_redirect
                    .get(format!("http://{addr}/"))
                    .header("authorization", "Bearer corrupt")
                    .send()
                    .await
                    .unwrap()
                    .status(),
                401
            );
            assert_eq!(
                no_redirect
                    .get(format!("http://{addr}/"))
                    .header("cookie", &cookie)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                401
            );

            // 4. Restoring a valid rotated token recovers auth while keeping pre-corruption cookie invalid.
            let tok2 = rotate_host_token_at(&token_path).unwrap();
            assert_eq!(
                no_redirect
                    .get(format!("http://{addr}/"))
                    .header("cookie", &cookie)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                401
            );
            assert_eq!(
                no_redirect
                    .get(format!("http://{addr}/"))
                    .header("authorization", format!("Bearer {tok2}"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                200
            );

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[test]
fn concurrent_first_time_token_creation_agrees_on_winner() {
    let dir = tempfile::tempdir().unwrap();
    let token_path = dir.path().join("host/token");
    let threads = 8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
    let results: Vec<String> = std::thread::scope(|sc| {
        (0..threads)
            .map(|_| {
                let b = barrier.clone();
                let p = token_path.clone();
                sc.spawn(move || {
                    b.wait();
                    ensure_host_token_at(&p).unwrap()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    assert!(results.iter().all(|t| t == &results[0]), "all creators must agree on one token: {results:?}");
    let disk = std::fs::read_to_string(&token_path).unwrap();
    assert_eq!(disk.trim(), results[0]);
    let leftover_temps: Vec<_> = std::fs::read_dir(token_path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftover_temps.is_empty(), "leftover temp files: {leftover_temps:?}");
}

#[tokio::test]
async fn trusted_hosts_allows_normalized_proxy_host_and_rejects_untrusted() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = Lua::new();
            let srv = start_server(
                &lua,
                r#"{
                    token = false,
                    trusted_hosts = { "MARE.EXAMPLE", "api.internal:8443" },
                    handler = function(req) return { status = 200, body = req.path } end
                }"#,
            )
            .await;
            let addr: String = srv.call_method("addr", ()).unwrap();
            let client = reqwest::Client::new();

            // Trusted host without port matches both bare and ported Host headers (case-insensitive).
            let resp = client.get(format!("http://{addr}/ok")).header("host", "mare.example").send().await.unwrap();
            assert_eq!(resp.status(), 200);
            let resp =
                client.get(format!("http://{addr}/ok")).header("host", "mare.example:9000").send().await.unwrap();
            assert_eq!(resp.status(), 200);

            // Trusted host with explicit port matches only that port.
            let resp =
                client.get(format!("http://{addr}/ok")).header("host", "api.internal:8443").send().await.unwrap();
            assert_eq!(resp.status(), 200);
            let resp =
                client.get(format!("http://{addr}/ok")).header("host", "api.internal:9999").send().await.unwrap();
            assert_eq!(resp.status(), 403);

            // Untrusted host is still rejected.
            let resp = client.get(format!("http://{addr}/no")).header("host", "evil.example").send().await.unwrap();
            assert_eq!(resp.status(), 403);

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

fn run_http_serve_host_protect_child(mare_home: &Path) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(
        tokio::task::LocalSet::new().run_until(async {
            let lua = setup_lua();
            let token_file = mare_shared::paths::host_token_file();
            assert!(!token_file.exists(), "token file must not exist before test");

            // 1. Omitted token without accept_partial must refuse and write NO token file.
            let err_default: String = lua
                .load(r#"local s, e = mare.http.serve { handler = function() return nil end }; assert(s == nil); return e"#)
                .eval_async()
                .await
                .unwrap();
            assert!(err_default.contains("SANDBOX_INSUFFICIENT"), "{err_default}");
            assert!(err_default.contains("fs_host_protect"), "{err_default}");
            assert!(!token_file.exists(), "refused serve must not create token file");

            // 2. Accepting a different capability (fs_protect) must still refuse fs_host_protect.
            let err_other: String = lua
                .load(
                    r#"
                    local s, e = mare.http.serve {
                        accept_partial = { "fs_protect" },
                        handler = function() return nil end,
                    }
                    assert(s == nil)
                    return e
                "#,
                )
                .eval_async()
                .await
                .unwrap();
            assert!(err_other.contains("SANDBOX_INSUFFICIENT"), "{err_other}");
            assert!(err_other.contains("fs_host_protect"), "{err_other}");
            assert!(!token_file.exists(), "refused serve must not create token file");

            // 3. Static custom token does not use <state>/host/token and succeeds without accept_partial.
            let static_srv = start_server(
                &lua,
                r#"{ token = "static-custom-tok", handler = function() return { status = 200, body = "static" } end }"#,
            )
            .await;
            let static_addr: String = static_srv.call_method("addr", ()).unwrap();
            let resp = reqwest::Client::new()
                .get(format!("http://{static_addr}/"))
                .header("authorization", "Bearer static-custom-tok")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert!(!token_file.exists(), "static token must not create runtime token file");
            static_srv.call_async_method::<()>("close", ()).await.unwrap();

            // 4. Explicit accept_partial = { "fs_host_protect" } succeeds, creates 0600 token, and serves.
            let srv = start_server(
                &lua,
                r#"{ accept_partial = { "fs_host_protect" }, handler = function() return { status = 200, body = "accepted" } end }"#,
            )
            .await;
            let addr: String = srv.call_method("addr", ()).unwrap();
            assert!(token_file.exists(), "accepted serve must create runtime token file under {}", mare_home.display());
            let tok = std::fs::read_to_string(&token_file).unwrap();
            assert_eq!(tok.len(), 43);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(&token_file).unwrap().permissions().mode() & 0o777, 0o600);
            }
            let resp = reqwest::Client::new()
                .get(format!("http://{addr}/"))
                .header("authorization", format!("Bearer {tok}"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "accepted");
            srv.call_async_method::<()>("close", ()).await.unwrap();
        }),
    );
}

#[test]
fn http_serve_enforces_fs_host_protect_strictly_unless_accepted() {
    const CHILD: &str = "MARE_TEST_HTTP_SERVE_FS_HOST_PROTECT";
    if let Ok(home_str) = std::env::var(CHILD) {
        run_http_serve_host_protect_child(Path::new(&home_str));
        std::process::exit(0);
    }

    // 1. All platforms: narrowing caps to omit fs_host_protect must strictly refuse unless accepted.
    let home_caps = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "http_serve::sec_tests::http_serve_enforces_fs_host_protect_strictly_unless_accepted"])
        .env(CHILD, home_caps.path())
        .env("MARE_HOME", home_caps.path())
        .env("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "narrowed caps child failed: {out:?}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Linux Landlock backend (if available): real Landlock backend lacks fs_host_protect and must refuse unless accepted.
    #[cfg(target_os = "linux")]
    if crate::ossandbox::landlock_abi().is_some() {
        let home_ll = tempfile::tempdir().unwrap();
        let out_ll = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "http_serve::sec_tests::http_serve_enforces_fs_host_protect_strictly_unless_accepted"])
            .env(CHILD, home_ll.path())
            .env("MARE_HOME", home_ll.path())
            .env("MARE_SANDBOX_BACKEND", "landlock")
            .env_remove("MARE_SANDBOX_CAPS")
            .output()
            .unwrap();
        assert!(
            out_ll.status.success(),
            "landlock child failed: {out_ll:?}\nstderr:\n{}",
            String::from_utf8_lossy(&out_ll.stderr)
        );
    }
}
