use std::time::Duration;

use super::*;
use futures_util::{SinkExt, StreamExt};
use mlua::ObjectLike;
use tokio_tungstenite::tungstenite::Message as ClientWsMsg;

fn setup_lua() -> Lua {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    crate::task::install(&lua, &mare).unwrap();
    crate::http::install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua
}

async fn start_serve_with_hooks(lua: &Lua, opts_expr: &str) -> (mlua::AnyUserData, Arc<super::ws::ServeTestHooks>) {
    let hooks = Arc::new(super::ws::ServeTestHooks::default());
    let opts: mlua::Table = lua.load(opts_expr).eval().unwrap();
    let mv = super::serve_with_hooks(lua.clone(), opts, hooks.clone()).await.unwrap();
    let ud = match mv.into_iter().next().unwrap() {
        mlua::Value::UserData(ud) => ud,
        other => panic!("expected HttpServer userdata, got {other:?}"),
    };
    (ud, hooks)
}

#[test]
fn is_loopback_host_checks() {
    assert!(is_loopback_host("127.0.0.1"));
    assert!(is_loopback_host("127.0.1.1"));
    assert!(is_loopback_host("::1"));
    assert!(is_loopback_host("[::1]"));
    assert!(is_loopback_host("localhost"));
    assert!(is_loopback_host("LOCALHOST"));

    assert!(!is_loopback_host("0.0.0.0"));
    assert!(!is_loopback_host("::"));
    assert!(!is_loopback_host("192.168.1.10"));
    assert!(!is_loopback_host("10.0.0.1"));
    assert!(!is_loopback_host("example.com"));
    assert!(!is_loopback_host(""));
}

#[test]
fn is_valid_loopback_host_header_checks() {
    assert!(is_valid_loopback_host_header("localhost"));
    assert!(is_valid_loopback_host_header("LOCALHOST:3000"));
    assert!(is_valid_loopback_host_header("127.0.0.1"));
    assert!(is_valid_loopback_host_header("127.0.0.1:8080"));
    assert!(is_valid_loopback_host_header("127.0.1.1:8080"));
    assert!(is_valid_loopback_host_header("[::1]"));
    assert!(is_valid_loopback_host_header("[::1]:8080"));

    assert!(!is_valid_loopback_host_header(""));
    assert!(!is_valid_loopback_host_header("evil.com"));
    assert!(!is_valid_loopback_host_header("evil.com:8080"));
    assert!(!is_valid_loopback_host_header("localhost.evil.com:8080"));
    assert!(!is_valid_loopback_host_header("192.168.1.1:8080"));
    assert!(!is_valid_loopback_host_header("0.0.0.0:8080"));
    assert!(!is_valid_loopback_host_header("[::]:8080"));
    assert!(!is_valid_loopback_host_header("localhost:"));
    assert!(!is_valid_loopback_host_header("localhost:abc"));
    assert!(!is_valid_loopback_host_header("[localhost]"));
}

#[tokio::test]
async fn loopback_http_request_and_server_close() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            local body = req:body()
                            return {
                                status = 201,
                                headers = { ["x-reply"] = "ok", ["content-type"] = "text/plain" },
                                body = req.method .. ":" .. req.path .. ":" .. (req.query.foo or "") .. ":" .. (req.headers["x-test"] or "") .. ":" .. body,
                            }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            assert!(addr.starts_with("127.0.0.1:"), "expected loopback addr, got {addr}");

            let client = reqwest::Client::new();
            let resp = client
                .post(format!("http://{addr}/hello?foo=bar"))
                .header("x-test", "v1")
                .body("payload")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 201);
            assert_eq!(resp.headers().get("x-reply").unwrap(), "ok");
            let text = resp.text().await.unwrap();
            assert_eq!(text, "POST:/hello:bar:v1:payload");

            srv.call_async_method::<()>("close", ()).await.unwrap();
            // Listener is dropped before close() returns: connecting must fail immediately.
            assert!(tokio::net::TcpStream::connect(&addr).await.is_err());
        })
        .await;
}

#[tokio::test]
async fn streaming_sse_response() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(_req)
                            local i = 0
                            return {
                                status = 200,
                                body = function()
                                    i = i + 1
                                    if i == 1 then
                                        return { id = "1", event = "tick", data = "alpha" }
                                    elseif i == 2 then
                                        return { event = "multi", data = "line1\nline2" }
                                    elseif i == 3 then
                                        return "data: raw\n\n"
                                    end
                                    return nil
                                end
                            }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let client = reqwest::Client::new();
            let resp = client.get(format!("http://{addr}/events")).send().await.unwrap();
            assert_eq!(resp.status(), 200);
            assert!(resp.headers().get("content-type").unwrap().to_str().unwrap().starts_with("text/event-stream"));
            let body = resp.text().await.unwrap();
            assert_eq!(
                body,
                "id: 1\nevent: tick\ndata: alpha\n\nevent: multi\ndata: line1\ndata: line2\n\ndata: raw\n\n"
            );

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn websocket_upgrade_echo() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            local ws, err = req:upgrade()
                            if not ws then
                                return { status = 400, body = err }
                            end
                            while true do
                                local msg = ws:recv()
                                if not msg then
                                    break
                                end
                                ws:send("echo:" .. msg)
                            end
                            ws:close()
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            ws.send(ClientWsMsg::Text("hello".into())).await.unwrap();
            let reply1 = ws.next().await.unwrap().unwrap();
            assert_eq!(reply1, ClientWsMsg::Text("echo:hello".into()));

            ws.send(ClientWsMsg::Text("world".into())).await.unwrap();
            let reply2 = ws.next().await.unwrap().unwrap();
            assert_eq!(reply2, ClientWsMsg::Text("echo:world".into()));

            ws.close(None).await.unwrap();
            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn websocket_binary_frames_preserve_arbitrary_bytes() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            local ws, err = req:upgrade()
                            if not ws then
                                return { status = 400, body = err }
                            end
                            while true do
                                local msg, _reason, is_bin = ws:recv()
                                if not msg then
                                    break
                                end
                                ws:send(msg, { binary = is_bin })
                            end
                            ws:close()
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            let payload: Vec<u8> = vec![0x00, 0x01, 0x7f, 0x80, 0xfe, 0xff, 0x00, 0xff];
            ws.send(ClientWsMsg::Binary(payload.clone().into())).await.unwrap();
            let reply = ws.next().await.unwrap().unwrap();
            assert_eq!(reply, ClientWsMsg::Binary(payload.into()));

            ws.close(None).await.unwrap();
            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn non_loopback_rejected_unconditionally() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            for host in ["0.0.0.0", "192.168.1.10", "::"] {
                let err: String = lua
                    .load(format!(
                        r#"
                        local srv, err = mare.http.serve {{
                            host = "{host}",
                            handler = function() return {{ status = 200 }} end
                        }}
                        assert(srv == nil)
                        return err
                    "#
                    ))
                    .eval_async()
                    .await
                    .unwrap();
                assert!(err.contains("loopback"), "expected loopback error for {host}, got: {err}");
            }
        })
        .await;
}

#[tokio::test]
async fn host_header_dns_rebinding_rejected() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(_req)
                            return { status = 200, body = "ok" }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();

            async fn raw_request(addr: &str, req_bytes: &[u8]) -> String {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                stream.write_all(req_bytes).await.unwrap();
                let mut buf = Vec::new();
                stream.read_to_end(&mut buf).await.unwrap();
                String::from_utf8_lossy(&buf).into_owned()
            }

            let r_evil =
                raw_request(&addr, b"GET / HTTP/1.1\r\nHost: evil.com:8080\r\nConnection: close\r\n\r\n").await;
            assert!(r_evil.starts_with("HTTP/1.1 403"), "expected 403, got: {r_evil}");

            let r_sub =
                raw_request(&addr, b"GET / HTTP/1.1\r\nHost: localhost.evil.com\r\nConnection: close\r\n\r\n").await;
            assert!(r_sub.starts_with("HTTP/1.1 403"), "expected 403, got: {r_sub}");

            let r_missing = raw_request(&addr, b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n").await;
            assert!(r_missing.starts_with("HTTP/1.1 403"), "expected 403, got: {r_missing}");

            let r_ok = raw_request(&addr, b"GET / HTTP/1.1\r\nHost: localhost:9999\r\nConnection: close\r\n\r\n").await;
            assert!(r_ok.starts_with("HTTP/1.1 200"), "expected 200, got: {r_ok}");
            assert!(r_ok.ends_with("ok"));

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn close_cancels_active_connections_and_handlers() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
            let notify_fn = lua
                .create_function(move |_, ()| {
                    if let Some(tx) = started_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    Ok(())
                })
                .unwrap();
            lua.globals().set("notify_started", notify_fn).unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            notify_started()
                            -- Block indefinitely until cancelled or aborted by server:close()
                            req.cancel:wait()
                            return { status = 200, body = "done" }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let client_task = tokio::task::spawn_local(async move {
                let client = reqwest::Client::new();
                client.get(format!("http://{addr}/hang")).send().await
            });

            // Deterministic wait until the handler is actively running in-flight.
            started_rx.await.unwrap();

            // close() must cancel the in-flight handler and terminate the active connection.
            srv.call_async_method::<()>("close", ()).await.unwrap();

            let res = client_task.await.unwrap();
            if let Ok(resp) = res {
                assert_eq!(resp.status(), 503);
            }
        })
        .await;
}

#[tokio::test]
async fn token_auth_enforced_on_requests() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        token = "secret-123",
                        handler = function(_req)
                            return { status = 200, body = "authorized" }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let client = reqwest::Client::new();

            let r1 = client.get(format!("http://{addr}/")).send().await.unwrap();
            assert_eq!(r1.status(), 401);

            let r2 =
                client.get(format!("http://{addr}/")).header("authorization", "Bearer wrong").send().await.unwrap();
            assert_eq!(r2.status(), 401);

            let r3 = client
                .get(format!("http://{addr}/"))
                .header("authorization", "Bearer secret-123")
                .send()
                .await
                .unwrap();
            assert_eq!(r3.status(), 200);
            assert_eq!(r3.text().await.unwrap(), "authorized");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[test]
fn is_loopback_ip_checks() {
    assert!(is_loopback_ip("127.0.0.1".parse().unwrap()));
    assert!(is_loopback_ip("::1".parse().unwrap()));
    assert!(is_loopback_ip("::ffff:127.0.0.1".parse().unwrap()));
    assert!(!is_loopback_ip("0.0.0.0".parse().unwrap()));
    assert!(!is_loopback_ip("192.168.1.1".parse().unwrap()));
    assert!(!is_loopback_ip("::".parse().unwrap()));
}

#[tokio::test]
async fn localhost_bind_verifies_loopback_addr() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        host = "localhost",
                        handler = function() return { status = 200, body = "ok" } end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();
            let addr_str: String = srv.call_method("addr", ()).unwrap();
            let addr: SocketAddr = addr_str.parse().unwrap();
            assert!(is_loopback_ip(addr.ip()), "expected loopback addr, got {addr}");
            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn client_disconnect_cancels_request_token() {
    use tokio::io::AsyncWriteExt;

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
            let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));

            lua.globals()
                .set(
                    "notify_started",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = started_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "notify_cancelled",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = cancelled_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            notify_started()
                            req.cancel:wait()
                            notify_cancelled()
                            return { status = 200, body = "done" }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
            stream.write_all(b"GET /hang HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").await.unwrap();

            started_rx.await.unwrap();
            drop(stream);

            tokio::time::timeout(Duration::from_secs(3), cancelled_rx)
                .await
                .expect("req.cancel should be cancelled on client disconnect")
                .unwrap();

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn sse_client_disconnect_cancels_request_token() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));
            lua.globals()
                .set(
                    "watch_cancel",
                    lua.create_function(move |_, tok: mlua::AnyUserData| {
                        let t = tok.borrow::<crate::task::Token>()?.0.clone();
                        let tx_arc = cancelled_tx.clone();
                        tokio::task::spawn_local(async move {
                            t.cancelled().await;
                            if let Some(tx) = tx_arc.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        });
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            watch_cancel(req.cancel)
                            local sent = false
                            return {
                                status = 200,
                                body = function()
                                    if not sent then
                                        sent = true
                                        return { data = "first" }
                                    end
                                    req.cancel:wait()
                                    return nil
                                end
                            }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let client = reqwest::Client::new();
            let mut resp = client.get(format!("http://{addr}/events")).send().await.unwrap();
            assert_eq!(resp.status(), 200);
            let first = resp.chunk().await.unwrap();
            assert!(first.is_some());
            drop(resp);

            tokio::time::timeout(Duration::from_secs(3), cancelled_rx)
                .await
                .expect("SSE req.cancel should be cancelled on client disconnect")
                .unwrap();

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn bounded_concurrency_enforced() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let active = Arc::new(AtomicUsize::new(0));
            let max_seen = Arc::new(AtomicUsize::new(0));
            let (two_active_tx, two_active_rx) = oneshot::channel::<()>();
            let two_active_tx = Arc::new(std::sync::Mutex::new(Some(two_active_tx)));
            let release = Arc::new(tokio::sync::Notify::new());

            let active_enter = active.clone();
            let max_seen_enter = max_seen.clone();
            let release_enter = release.clone();
            lua.globals()
                .set(
                    "enter_and_wait",
                    lua.create_async_function(move |_, ()| {
                        let active = active_enter.clone();
                        let max_seen = max_seen_enter.clone();
                        let two_tx = two_active_tx.clone();
                        let rel = release_enter.clone();
                        async move {
                            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                            max_seen.fetch_max(cur, Ordering::SeqCst);
                            if cur == 2
                                && let Some(tx) = two_tx.lock().unwrap().take()
                            {
                                let _ = tx.send(());
                            }
                            rel.notified().await;
                            active.fetch_sub(1, Ordering::SeqCst);
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        max_concurrency = 2,
                        handler = function(_req)
                            enter_and_wait()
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
            let mut handles = Vec::new();
            for _ in 0..4 {
                let c = client.clone();
                let url = format!("http://{addr}/");
                handles.push(tokio::task::spawn_local(async move { c.get(url).send().await.unwrap().status() }));
            }

            two_active_rx.await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(max_seen.load(Ordering::SeqCst) <= 2, "concurrency exceeded cap");

            let finisher = tokio::task::spawn_local(async move {
                for _ in 0..40 {
                    release.notify_waiters();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });

            for h in handles {
                assert_eq!(h.await.unwrap(), 200);
            }
            finisher.abort();
            assert_eq!(max_seen.load(Ordering::SeqCst), 2);

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_connection_cap_enforced() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        max_connections = 1,
                        handler = function(req)
                            if req.path == "/ws" then
                                local ws, err = req:upgrade()
                                assert(ws, err)
                                ws:send("ready")
                                req.cancel:wait()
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
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);
            let msg = ws.next().await.unwrap().unwrap();
            assert_eq!(msg.to_text().unwrap(), "ready");

            let client = reqwest::Client::new();
            let second_req = client.get(format!("http://{addr}/ping")).send();
            let blocked = tokio::time::timeout(Duration::from_millis(150), second_req).await;
            assert!(blocked.is_err(), "second connection should wait while WS holds conn_sem permit");

            ws.close(None).await.unwrap();
            drop(ws);
            let ok = tokio::time::timeout(Duration::from_secs(3), client.get(format!("http://{addr}/ping")).send())
                .await
                .expect("second connection should proceed after WS closes")
                .unwrap();
            assert_eq!(ok.status(), 200);

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn max_concurrency_and_connections_clamp_and_validate() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (bad_concur, err1): (Option<mlua::AnyUserData>, Option<String>) = lua
                .load("return mare.http.serve { max_concurrency = 0, handler = function() return nil end }")
                .eval_async()
                .await
                .unwrap();
            assert!(bad_concur.is_none());
            assert!(err1.unwrap().contains("max_concurrency"));

            let (neg_concur, err2): (Option<mlua::AnyUserData>, Option<String>) = lua
                .load("return mare.http.serve { max_concurrency = -5, handler = function() return nil end }")
                .eval_async()
                .await
                .unwrap();
            assert!(neg_concur.is_none());
            assert!(err2.unwrap().contains("max_concurrency"));

            let (bad_conn, err3): (Option<mlua::AnyUserData>, Option<String>) = lua
                .load("return mare.http.serve { max_connections = 0, handler = function() return nil end }")
                .eval_async()
                .await
                .unwrap();
            assert!(bad_conn.is_none());
            assert!(err3.unwrap().contains("max_connections"));

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        max_concurrency = math.maxinteger,
                        max_connections = math.maxinteger,
                        handler = function(_req)
                            return { status = 200, body = "clamped" }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "clamped");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_full_recv_queue_disconnect_cancels() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));
            lua.globals()
                .set(
                    "watch_ws_cancel",
                    lua.create_function(move |_, tok: mlua::AnyUserData| {
                        let t = tok.borrow::<crate::task::Token>()?.0.clone();
                        let tx_arc = cancelled_tx.clone();
                        tokio::task::spawn_local(async move {
                            t.cancelled().await;
                            if let Some(tx) = tx_arc.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        });
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                r#"
                    return {
                        handler = function(req)
                            watch_ws_cancel(req.cancel)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            req.cancel:wait()
                            return nil
                        end
                    }
                "#,
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            let mut full_notified = std::pin::pin!(hooks.on_inbound_full.notified());
            full_notified.as_mut().enable();
            for i in 0..super::WS_QUEUE_CAPACITY {
                ws.send(ClientWsMsg::Text(format!("msg-{i}").into())).await.unwrap();
            }
            tokio::time::timeout(Duration::from_secs(3), full_notified)
                .await
                .expect("server should reach full inbound queue deterministically");
            ws.close(None).await.unwrap();

            tokio::time::timeout(Duration::from_secs(3), cancelled_rx)
                .await
                .expect("WS req.cancel should be cancelled even when recv queue is full")
                .unwrap();

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_slow_consumer_up_to_limit_delivers_all() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (cancelled_tx, mut cancelled_rx) = oneshot::channel::<()>();
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));
            lua.globals()
                .set(
                    "watch_ws_cancel",
                    lua.create_function(move |_, tok: mlua::AnyUserData| {
                        let t = tok.borrow::<crate::task::Token>()?.0.clone();
                        let tx_arc = cancelled_tx.clone();
                        tokio::task::spawn_local(async move {
                            t.cancelled().await;
                            if let Some(tx) = tx_arc.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        });
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let (resume_tx, resume_rx) = oneshot::channel::<()>();
            let resume_rx = Arc::new(tokio::sync::Mutex::new(Some(resume_rx)));
            lua.globals()
                .set(
                    "wait_resume",
                    lua.create_async_function(move |_, ()| {
                        let rx_arc = resume_rx.clone();
                        async move {
                            if let Some(rx) = rx_arc.lock().await.take() {
                                let _ = rx.await;
                            }
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();

            let (got_tx, got_rx) = oneshot::channel::<Vec<String>>();
            let got_tx = Arc::new(std::sync::Mutex::new(Some(got_tx)));
            lua.globals()
                .set(
                    "report_msgs",
                    lua.create_function(move |_, msgs: Vec<String>| {
                        if let Some(tx) = got_tx.lock().unwrap().take() {
                            let _ = tx.send(msgs);
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let total = super::WS_QUEUE_CAPACITY;
            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                &format!(
                    r#"
                    return {{
                        max_connections = 1,
                        handler = function(req)
                            if req.path == "/ping" then
                                return {{ status = 200, body = "ok" }}
                            end
                            watch_ws_cancel(req.cancel)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            wait_resume()
                            local msgs = {{}}
                            for i = 1, {total} do
                                local data, cerr = ws:recv()
                                assert(data, cerr)
                                msgs[i] = data
                            end
                            report_msgs(msgs)
                            req.cancel:wait()
                            return nil
                        end
                    }}
                "#
                ),
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            let mut full_notified = std::pin::pin!(hooks.on_inbound_full.notified());
            full_notified.as_mut().enable();
            for i in 0..total {
                ws.send(ClientWsMsg::Text(format!("msg-{i}").into())).await.unwrap();
            }
            tokio::time::timeout(Duration::from_secs(3), full_notified)
                .await
                .expect("server should reach bounded inbound queue capacity");
            assert!(cancelled_rx.try_recv().is_err(), "WS must stay open up to bounded inbound limit");

            // Resume consumption and verify all messages are delivered intact.
            let _ = resume_tx.send(());
            let msgs = tokio::time::timeout(Duration::from_secs(3), got_rx)
                .await
                .expect("consumer should receive all queued messages after resuming")
                .unwrap();
            assert_eq!(msgs.len(), total);
            for (i, m) in msgs.iter().enumerate() {
                assert_eq!(m, &format!("msg-{i}"));
            }

            // Direct TCP drop (no Close frame) releases both req.cancel and conn_sem permit.
            drop(ws);

            tokio::time::timeout(Duration::from_secs(3), &mut cancelled_rx)
                .await
                .expect("WS req.cancel should be cancelled promptly after direct TCP drop")
                .unwrap();

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("conn_sem permit should be released promptly after direct TCP drop")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_direct_tcp_drop_releases_cancel_and_permit() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));
            lua.globals()
                .set(
                    "watch_ws_cancel",
                    lua.create_function(move |_, tok: mlua::AnyUserData| {
                        let t = tok.borrow::<crate::task::Token>()?.0.clone();
                        let tx_arc = cancelled_tx.clone();
                        tokio::task::spawn_local(async move {
                            t.cancelled().await;
                            if let Some(tx) = tx_arc.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        });
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        max_connections = 1,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            watch_ws_cancel(req.cancel)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            req.cancel:wait()
                            return nil
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);
            ws.send(ClientWsMsg::Text("hello".into())).await.unwrap();

            // Direct TCP drop without Close frame.
            drop(ws);

            tokio::time::timeout(Duration::from_secs(3), cancelled_rx)
                .await
                .expect("WS req.cancel should be cancelled promptly on direct TCP drop")
                .unwrap();

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("conn_sem permit should be released promptly on direct TCP drop")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_outbound_blocked_send_disconnect_releases_cancel_and_permit() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (cancelled_tx, mut cancelled_rx) = oneshot::channel::<()>();
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));
            lua.globals()
                .set(
                    "watch_ws_cancel",
                    lua.create_function(move |_, tok: mlua::AnyUserData| {
                        let t = tok.borrow::<crate::task::Token>()?.0.clone();
                        let tx_arc = cancelled_tx.clone();
                        tokio::task::spawn_local(async move {
                            t.cancelled().await;
                            if let Some(tx) = tx_arc.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        });
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let (start_tx, start_rx) = oneshot::channel::<()>();
            let start_rx = Arc::new(AsyncMutex::new(Some(start_rx)));
            lua.globals()
                .set(
                    "wait_ws_start",
                    lua.create_async_function(move |_, ()| {
                        let rx_arc = start_rx.clone();
                        async move {
                            if let Some(rx) = rx_arc.lock().await.take() {
                                let _ = rx.await;
                            }
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();

            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                r#"
                    return {
                        max_connections = 1,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            watch_ws_cancel(req.cancel)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            wait_ws_start()
                            pcall(function() ws:send("hello") end)
                            req.cancel:wait()
                            return nil
                        end
                    }
                "#,
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();
            let mut blocked = std::pin::pin!(hooks.on_ws_write_pending.notified());
            blocked.as_mut().enable();
            let (ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);
            hooks.block_ws_writes.store(true, Ordering::Release);
            let _ = start_tx.send(());

            // Controllable IO returns Poll::Pending in poll_write, proving sink.send is actually blocked.
            tokio::time::timeout(Duration::from_secs(3), blocked)
                .await
                .expect("server sink.send should block in poll_write deterministically");
            assert!(cancelled_rx.try_recv().is_err(), "WS should still be open while outbound is blocked");

            // Direct TCP drop while sink.send is blocked.
            drop(ws);

            tokio::time::timeout(Duration::from_secs(3), &mut cancelled_rx)
                .await
                .expect("WS req.cancel should be cancelled promptly after outbound-blocked disconnect")
                .unwrap();

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("conn_sem permit should be released promptly after outbound-blocked disconnect")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_outbound_blocked_send_cancel_releases_permit() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let captured_tok = Arc::new(std::sync::Mutex::new(None::<tokio_util::sync::CancellationToken>));
            let captured_tok_lua = captured_tok.clone();
            lua.globals()
                .set(
                    "capture_ws_cancel",
                    lua.create_function(move |_, tok: mlua::AnyUserData| {
                        let t = tok.borrow::<crate::task::Token>()?.0.clone();
                        *captured_tok_lua.lock().unwrap() = Some(t);
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let (start_tx, start_rx) = oneshot::channel::<()>();
            let start_rx = Arc::new(AsyncMutex::new(Some(start_rx)));
            lua.globals()
                .set(
                    "wait_ws_start",
                    lua.create_async_function(move |_, ()| {
                        let rx_arc = start_rx.clone();
                        async move {
                            if let Some(rx) = rx_arc.lock().await.take() {
                                let _ = rx.await;
                            }
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();

            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                r#"
                    return {
                        max_connections = 1,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            capture_ws_cancel(req.cancel)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            wait_ws_start()
                            pcall(function() ws:send("hello") end)
                            return nil
                        end
                    }
                "#,
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();
            let mut blocked = std::pin::pin!(hooks.on_ws_write_pending.notified());
            blocked.as_mut().enable();
            let (_ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);
            hooks.block_ws_writes.store(true, Ordering::Release);
            let _ = start_tx.send(());

            // Wait until sink.send actually returns Poll::Pending in poll_write.
            tokio::time::timeout(Duration::from_secs(3), blocked)
                .await
                .expect("server sink.send should block in poll_write deterministically");

            // Cancel req.cancel while sink.send is blocked; w_handle must unblock and drop permit.
            let tok = captured_tok.lock().unwrap().take().expect("cancel token captured");
            tok.cancel();

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("conn_sem permit should be released promptly after cancelling outbound-blocked WS")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn post_expect_100_continue_unread_body_disconnect_cancels_and_releases_permits() {
    use tokio::io::AsyncWriteExt;

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
            let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));

            lua.globals()
                .set(
                    "notify_started",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = started_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "notify_cancelled",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = cancelled_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        max_connections = 1,
                        max_concurrency = 1,
                        close_grace_ms = 80,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            notify_started()
                            req.cancel:wait()
                            notify_cancelled()
                            return nil
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
            stream
                .write_all(
                    b"POST /hang HTTP/1.1\r\nHost: 127.0.0.1\r\nExpect: 100-continue\r\nContent-Length: 10\r\n\r\n",
                )
                .await
                .unwrap();

            started_rx.await.unwrap();
            drop(stream);

            tokio::time::timeout(Duration::from_secs(3), cancelled_rx)
                .await
                .expect("req.cancel should be cancelled on Expect: 100-continue disconnect without body read")
                .unwrap();

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("permits should be released after Expect: 100-continue disconnect")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn handler_ignoring_cancel_aborted_on_disconnect_releases_permits() {
    use tokio::io::AsyncWriteExt;

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));

            lua.globals()
                .set(
                    "notify_started",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = started_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "hang_forever",
                    lua.create_async_function(|_, ()| async move {
                        std::future::pending::<()>().await;
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        max_connections = 1,
                        max_concurrency = 1,
                        close_grace_ms = 80,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            notify_started()
                            hang_forever()
                            return { status = 200, body = "unreachable" }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
            stream.write_all(b"GET /stuck HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.unwrap();

            started_rx.await.unwrap();
            drop(stream);

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("handler ignoring req.cancel should be aborted on disconnect, releasing permits")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn plain_http_response_cancel_reflects_subsequent_connection_close() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (cancelled_tx, mut cancelled_rx) = oneshot::channel::<()>();
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));
            lua.globals()
                .set(
                    "watch_req_cancel",
                    lua.create_function(move |_, tok: mlua::AnyUserData| {
                        let t = tok.borrow::<crate::task::Token>()?.0.clone();
                        let tx_arc = cancelled_tx.clone();
                        tokio::task::spawn_local(async move {
                            t.cancelled().await;
                            if let Some(tx) = tx_arc.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        });
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            watch_req_cancel(req.cancel)
                            return { status = 200, body = "ok" }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
            stream.write_all(b"GET /bg HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.unwrap();

            let mut buf = vec![0u8; 512];
            let mut acc = Vec::new();
            loop {
                let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf)).await.unwrap().unwrap();
                assert!(n > 0);
                acc.extend_from_slice(&buf[..n]);
                if acc.ends_with(b"\r\n\r\nok") {
                    break;
                }
            }
            tokio::task::yield_now().await;
            assert!(cancelled_rx.try_recv().is_err(), "req.cancel must stay live while keep-alive conn is open");

            drop(stream);
            tokio::time::timeout(Duration::from_secs(3), &mut cancelled_rx)
                .await
                .expect("req.cancel should be cancelled when keep-alive connection closes")
                .unwrap();

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_close_delivers_queued_frames_with_code_reason() {
    use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (resume_tx, resume_rx) = oneshot::channel::<()>();
            let resume_rx = Arc::new(tokio::sync::Mutex::new(Some(resume_rx)));
            lua.globals()
                .set(
                    "wait_resume",
                    lua.create_async_function(move |_, ()| {
                        let rx_arc = resume_rx.clone();
                        async move {
                            if let Some(rx) = rx_arc.lock().await.take() {
                                let _ = rx.await;
                            }
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();

            let (got_tx, got_rx) = oneshot::channel::<(Vec<String>, String)>();
            let got_tx = Arc::new(std::sync::Mutex::new(Some(got_tx)));
            lua.globals()
                .set(
                    "report_result",
                    lua.create_function(move |_, (msgs, why): (Vec<String>, String)| {
                        if let Some(tx) = got_tx.lock().unwrap().take() {
                            let _ = tx.send((msgs, why));
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                r#"
                    return {
                        handler = function(req)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            wait_resume()
                            local msgs = {}
                            local close_why = ""
                            while true do
                                local data, cerr = ws:recv()
                                if not data then
                                    close_why = cerr or ""
                                    break
                                end
                                table.insert(msgs, data)
                            end
                            report_result(msgs, close_why)
                            return nil
                        end
                    }
                "#,
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            let mut terminal_notified = std::pin::pin!(hooks.on_inbound_terminal.notified());
            terminal_notified.as_mut().enable();
            for i in 0..super::WS_QUEUE_CAPACITY {
                ws.send(ClientWsMsg::Text(format!("msg-{i}").into())).await.unwrap();
            }
            ws.send(ClientWsMsg::Close(Some(CloseFrame { code: CloseCode::Library(4001), reason: "bye-now".into() })))
                .await
                .unwrap();

            tokio::time::timeout(Duration::from_secs(3), terminal_notified)
                .await
                .expect("server should record terminal Close frame even when inbound queue is full");

            let _ = resume_tx.send(());
            let (msgs, why) = tokio::time::timeout(Duration::from_secs(3), got_rx)
                .await
                .expect("consumer should drain all queued frames before Close")
                .unwrap();
            assert_eq!(msgs.len(), super::WS_QUEUE_CAPACITY);
            for (i, m) in msgs.iter().enumerate() {
                assert_eq!(m, &format!("msg-{i}"));
            }
            assert_eq!(why, "closed (4001: bye-now)");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_client_close_flushes_close_reply() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            req.cancel:wait()
                            return nil
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            ws.send(ClientWsMsg::Close(None)).await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(3), ws.next())
                .await
                .expect("server should flush Close reply frame")
                .expect("stream should yield Close reply")
                .expect("Close reply should not be a protocol error");
            assert!(matches!(reply, ClientWsMsg::Close(_)), "expected Close reply, got {reply:?}");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_inbound_queue_overflow_closes_and_releases_permits() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));
            lua.globals()
                .set(
                    "watch_ws_cancel",
                    lua.create_function(move |_, tok: mlua::AnyUserData| {
                        let t = tok.borrow::<crate::task::Token>()?.0.clone();
                        let tx_arc = cancelled_tx.clone();
                        tokio::task::spawn_local(async move {
                            t.cancelled().await;
                            if let Some(tx) = tx_arc.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        });
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                r#"
                    return {
                        max_connections = 1,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            watch_ws_cancel(req.cancel)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            req.cancel:wait()
                            return nil
                        end
                    }
                "#,
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            let mut full_notified = std::pin::pin!(hooks.on_inbound_full.notified());
            full_notified.as_mut().enable();
            for i in 0..super::WS_QUEUE_CAPACITY {
                ws.send(ClientWsMsg::Text(format!("msg-{i}").into())).await.unwrap();
            }
            tokio::time::timeout(Duration::from_secs(3), full_notified)
                .await
                .expect("server should reach bounded inbound queue capacity");

            // 65th message triggers explicit overflow policy and releases cancel + permit.
            ws.send(ClientWsMsg::Text("overflow-65".into())).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), cancelled_rx)
                .await
                .expect("inbound queue overflow should cancel req.cancel")
                .unwrap();

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("conn_sem permit should be released after inbound queue overflow")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn non_loopback_bound_addr_rejected() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let opts: mlua::Table = lua
                .load(
                    r#"
                    return {
                        host = "localhost",
                        handler = function() return { status = 200, body = "ok" } end
                    }
                "#,
                )
                .eval()
                .unwrap();
            let mv = super::serve_with_binder(lua.clone(), opts, |_host, _port| async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let non_loopback: SocketAddr = "192.0.2.1:8080".parse().unwrap();
                Ok((listener, non_loopback))
            })
            .await
            .unwrap();
            let vals: Vec<mlua::Value> = mv.into_iter().collect();
            assert_eq!(vals.len(), 2);
            assert!(matches!(vals[0], mlua::Value::Nil));
            let err = match &vals[1] {
                mlua::Value::String(s) => s.to_str().unwrap().to_string(),
                other => panic!("expected error string, got {other:?}"),
            };
            assert!(err.contains("non-loopback address 192.0.2.1"), "unexpected err: {err}");
        })
        .await;
}

#[test]
fn parse_limit_large_i64_clamps_safely() {
    let lua = setup_lua();
    let opts = lua.create_table().unwrap();
    opts.set("max_connections", 1i64 << 32).unwrap();
    let res = super::parse_limit(&opts, "max_connections", 256).unwrap().unwrap();
    let expected = usize::try_from(1u64 << 32).unwrap_or(usize::MAX).min(Semaphore::MAX_PERMITS);
    assert_eq!(res, expected);

    opts.set("max_connections", i64::MAX).unwrap();
    let res_max = super::parse_limit(&opts, "max_connections", 256).unwrap().unwrap();
    assert_eq!(res_max, Semaphore::MAX_PERMITS);
}

#[tokio::test]
async fn ws_handler_ignoring_cancel_aborted_on_disconnect_releases_permits() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));

            lua.globals()
                .set(
                    "notify_ws_started",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = started_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "hang_ws_forever",
                    lua.create_async_function(|_, ()| async move {
                        std::future::pending::<()>().await;
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        max_connections = 1,
                        max_concurrency = 1,
                        close_grace_ms = 80,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            notify_ws_started()
                            hang_ws_forever()
                            return nil
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            started_rx.await.unwrap();
            ws.send(ClientWsMsg::Close(None)).await.unwrap();
            drop(ws);

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("stuck WS handler ignoring cancel should be aborted on disconnect, releasing permits")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn unread_large_body_disconnect_cancels_and_releases_permits() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
            let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));

            lua.globals()
                .set(
                    "notify_req_started",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = started_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "notify_req_cancelled",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = cancelled_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                r#"
                    {
                        max_connections = 1,
                        max_concurrency = 1,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            notify_req_started()
                            req.cancel:wait()
                            notify_req_cancelled()
                            return { status = 499, body = "cancelled" }
                        end
                    }
                "#,
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();
            let mut stalled_notified = std::pin::pin!(hooks.on_duplex_stalled.notified());
            stalled_notified.as_mut().enable();

            let mut stream = TcpStream::connect(&addr).await.unwrap();
            let body = vec![b'a'; 128 * 1024];
            let header = format!("POST /wait HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n\r\n", body.len());
            stream.write_all(header.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            stream.flush().await.unwrap();

            tokio::time::timeout(Duration::from_secs(3), started_rx).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(3), stalled_notified)
                .await
                .expect("64 KiB duplex must saturate before disconnect");
            drop(stream);

            tokio::time::timeout(Duration::from_secs(3), cancelled_rx)
                .await
                .expect("unread >64KiB body disconnect must cancel req.cancel")
                .unwrap();

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("permits must be released after unread >64KiB body disconnect")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_close_with_idle_peer_read_half_releases_pump_and_socket() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        max_connections = 1,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            ws:recv()
                            ws:close()
                            return nil
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let stream = TcpStream::connect(&addr).await.unwrap();
            let (mut ws, resp) = tokio_tungstenite::client_async(format!("ws://{addr}/ws"), stream).await.unwrap();
            assert_eq!(resp.status(), 101);

            ws.send(ClientWsMsg::Close(None)).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, ClientWsMsg::Close(_)) {
                    break;
                }
            }

            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            let unfinished = srv.borrow::<HttpServer>().unwrap().tasks.unfinished_count();
            assert_eq!(
                unfinished, 0,
                "pump_handle and WS tasks must all exit even while peer TCP write half stays idle"
            );

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("next connection must succeed")
                .unwrap();
            assert_eq!(resp.status(), 200);

            drop(ws);
            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn keepalive_requests_do_not_accumulate_tasks() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            return { status = 200, body = "ok" }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            let req = format!("GET /ok HTTP/1.1\r\nHost: {addr}\r\n\r\n");
            let mut buf = [0u8; 512];
            for _ in 0..25 {
                stream.write_all(req.as_bytes()).await.unwrap();
                let n = stream.read(&mut buf).await.unwrap();
                assert!(String::from_utf8_lossy(&buf[..n]).contains("200 OK"));
            }

            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            let unfinished = srv.borrow::<HttpServer>().unwrap().tasks.unfinished_count();
            assert!(unfinished <= 1, "keep-alive requests must not accumulate watcher tasks, got {unfinished}");

            drop(stream);
            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn failed_upgrade_cancels_tokens_and_releases_permits() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let tokens = Arc::new(std::sync::Mutex::new(Vec::<tokio_util::sync::CancellationToken>::new()));
            let tokens_lua = tokens.clone();
            let (ws_entered_tx, ws_entered_rx) = oneshot::channel::<()>();
            let ws_entered_tx = Arc::new(std::sync::Mutex::new(Some(ws_entered_tx)));
            let (upgrade_proceed_tx, upgrade_proceed_rx) = oneshot::channel::<()>();
            let upgrade_proceed_rx = Arc::new(AsyncMutex::new(Some(upgrade_proceed_rx)));

            lua.globals()
                .set(
                    "record_cancel_tok",
                    lua.create_function(move |_, tok: mlua::AnyUserData| {
                        tokens_lua.lock().unwrap().push(tok.borrow::<crate::task::Token>()?.0.clone());
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "wait_upgrade_gate",
                    lua.create_async_function(move |_, ()| {
                        let entered = ws_entered_tx.clone();
                        let proceed = upgrade_proceed_rx.clone();
                        async move {
                            if let Some(tx) = entered.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = proceed.lock().await.take() {
                                let _ = rx.await;
                            }
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        max_connections = 1,
                        max_concurrency = 1,
                        close_grace_ms = 80,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            record_cancel_tok(req.cancel)
                            if req.path == "/http" then
                                return { status = 200, body = "http-ok" }
                            end
                            wait_upgrade_gate()
                            local ws, err = req:upgrade()
                            if not ws then
                                req.cancel:wait()
                                return nil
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
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            let http_req = format!("GET /http HTTP/1.1\r\nHost: {addr}\r\n\r\n");
            stream.write_all(http_req.as_bytes()).await.unwrap();
            let mut buf = [0u8; 512];
            let n = stream.read(&mut buf).await.unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).contains("http-ok"));

            let ws_req = format!(
                "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            );
            stream.write_all(ws_req.as_bytes()).await.unwrap();
            ws_entered_rx.await.unwrap();
            drop(stream);
            let _ = upgrade_proceed_tx.send(());

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("failed upgrade must release req_sem and conn_sem permits")
                .unwrap();
            assert_eq!(resp.status(), 200);

            let recorded = tokens.lock().unwrap().clone();
            assert_eq!(recorded.len(), 2);
            for (i, tok) in recorded.iter().enumerate() {
                assert!(tok.is_cancelled(), "token {i} on failed-upgrade connection must be cancelled");
            }

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_slow_but_continuously_consuming_drains_all_frames() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (got_tx, got_rx) = oneshot::channel::<(Vec<String>, String)>();
            let got_tx = Arc::new(std::sync::Mutex::new(Some(got_tx)));

            lua.globals()
                .set(
                    "sleep_ms",
                    lua.create_async_function(|_, ms: u64| async move {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "report_slow_msgs",
                    lua.create_function(move |_, (msgs, why): (Vec<String>, String)| {
                        if let Some(tx) = got_tx.lock().unwrap().take() {
                            let _ = tx.send((msgs, why));
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            local msgs = {}
                            local why = ""
                            while true do
                                local data, cerr = ws:recv()
                                if not data then
                                    why = cerr or ""
                                    break
                                end
                                sleep_ms(60)
                                table.insert(msgs, data)
                            end
                            report_slow_msgs(msgs, why)
                            return nil
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            for i in 0..15 {
                ws.send(ClientWsMsg::Text(format!("slow-{i}").into())).await.unwrap();
            }
            ws.send(ClientWsMsg::Close(None)).await.unwrap();
            drop(ws);

            let (msgs, why) = tokio::time::timeout(Duration::from_secs(5), got_rx)
                .await
                .expect("slow-but-progressing WS consumer must finish draining")
                .unwrap();
            let expected: Vec<String> = (0..15).map(|i| format!("slow-{i}")).collect();
            assert_eq!(msgs, expected);
            assert!(why.contains("closed"), "unexpected close reason: {why}");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn sse_error_after_full_queue_is_not_swallowed() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            local i = 0
                            return {
                                status = 200,
                                body = function()
                                    i = i + 1
                                    if i <= 20 then
                                        return "data: chunk-" .. i .. "\n\n"
                                    end
                                    error("boom-after-full")
                                end
                            }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let resp = reqwest::get(format!("http://{addr}/sse")).await.unwrap();
            assert_eq!(resp.status(), 200);
            let body_res = tokio::time::timeout(Duration::from_secs(3), resp.text()).await.unwrap();
            assert!(body_res.is_err(), "SSE stream error after full queue must propagate to client, not clean EOF");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_inbound_overflow_delivers_policy_close_frame() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                r#"
                    return {
                        handler = function(req)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            req.cancel:wait()
                            return nil
                        end
                    }
                "#,
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            let mut full_notified = std::pin::pin!(hooks.on_inbound_full.notified());
            full_notified.as_mut().enable();
            for i in 0..super::WS_QUEUE_CAPACITY {
                ws.send(ClientWsMsg::Text(format!("msg-{i}").into())).await.unwrap();
            }
            tokio::time::timeout(Duration::from_secs(3), full_notified).await.unwrap();
            ws.send(ClientWsMsg::Text("overflow".into())).await.unwrap();

            let mut got_policy_close = false;
            let deadline = tokio::time::timeout(Duration::from_secs(3), async {
                while let Some(item) = ws.next().await {
                    if let Ok(ClientWsMsg::Close(Some(frame))) = item {
                        if frame.code == tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy {
                            got_policy_close = true;
                        }
                        break;
                    }
                }
            });
            deadline.await.unwrap();
            assert!(got_policy_close, "client must receive Policy(1008) Close frame on inbound overflow");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn queued_expect_continue_disconnect_releases_conn_permit() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (hold_started_tx, hold_started_rx) = oneshot::channel::<()>();
            let hold_started_tx = Arc::new(std::sync::Mutex::new(Some(hold_started_tx)));
            let hold_release = Arc::new(tokio::sync::Notify::new());
            let hold_release_c = hold_release.clone();

            lua.globals()
                .set(
                    "notify_hold_started",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = hold_started_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "wait_hold_release",
                    lua.create_async_function(move |_, ()| {
                        let n = hold_release_c.clone();
                        async move {
                            n.notified().await;
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();

            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                r#"
                    {
                        max_connections = 2,
                        max_concurrency = 1,
                        handler = function(req)
                            if req.path == "/hold" then
                                notify_hold_started()
                                wait_hold_release()
                                return { status = 200, body = "held" }
                            end
                            return { status = 200, body = "ok" }
                        end
                    }
                "#,
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();

            // Connection 1 holds max_concurrency=1 and 1 of 2 connection permits (keep-alive).
            let mut conn1 = TcpStream::connect(&addr).await.unwrap();
            conn1.write_all(format!("GET /hold HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), hold_started_rx).await.unwrap().unwrap();

            // Connection 2 sends Expect: 100-continue and queues for req_sem, then disconnects.
            let mut permit_wait = std::pin::pin!(hooks.on_req_permit_wait.notified());
            permit_wait.as_mut().enable();
            let mut conn2 = TcpStream::connect(&addr).await.unwrap();
            conn2
                .write_all(
                    format!(
                        "POST /queued HTTP/1.1\r\nHost: {addr}\r\nExpect: 100-continue\r\nContent-Length: 100\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), permit_wait)
                .await
                .expect("queued request must enter req_sem permit wait");
            drop(conn2);

            // While conn1 STILL holds req_sem (and 1 of 2 connection permits), conn3 must be
            // accepted and enter req_sem permit wait, proving conn2 released its connection permit.
            let mut permit_wait3 = std::pin::pin!(hooks.on_req_permit_wait.notified());
            permit_wait3.as_mut().enable();
            let mut conn3 = TcpStream::connect(&addr).await.unwrap();
            conn3.write_all(format!("GET /ping HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), permit_wait3)
                .await
                .expect("conn3 must be accepted and enter req_sem permit wait before conn1 releases");

            // Now release conn1's request while keeping conn1's keep-alive TCP socket open.
            hold_release.notify_one();
            let mut buf = [0u8; 256];
            let n = tokio::time::timeout(Duration::from_secs(3), tokio::io::AsyncReadExt::read(&mut conn1, &mut buf))
                .await
                .unwrap()
                .unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).contains("held"));

            let mut buf3 = [0u8; 256];
            let n3 = tokio::time::timeout(Duration::from_secs(3), tokio::io::AsyncReadExt::read(&mut conn3, &mut buf3))
                .await
                .unwrap()
                .unwrap();
            let resp3 = String::from_utf8_lossy(&buf3[..n3]);
            assert!(resp3.contains("200 OK"), "expected 200 OK for conn3, got: {resp3}");
            assert!(resp3.contains("ok"), "expected ok body for conn3, got: {resp3}");

            drop(conn3);
            drop(conn1);
            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn ws_last_frame_processing_over_20ms_not_aborted_before_next_recv() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (trigger_send_tx, trigger_send_rx) = oneshot::channel::<()>();
            let trigger_send_rx = Arc::new(tokio::sync::Mutex::new(Some(trigger_send_rx)));
            let (done_tx, done_rx) = oneshot::channel::<(String, String)>();
            let done_tx = Arc::new(std::sync::Mutex::new(Some(done_tx)));

            lua.globals()
                .set(
                    "wait_trigger_send",
                    lua.create_async_function(move |_, ()| {
                        let rx = trigger_send_rx.clone();
                        async move {
                            if let Some(rx) = rx.lock().await.take() {
                                let _ = rx.await;
                            }
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "sleep_ms",
                    lua.create_async_function(|_, ms: u64| async move {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "report_last_frame_done",
                    lua.create_function(move |_, (msg, why): (String, String)| {
                        if let Some(tx) = done_tx.lock().unwrap().take() {
                            let _ = tx.send((msg, why));
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                r#"
                    {
                        close_grace_ms = 500,
                        handler = function(req)
                            local ws, err = req:upgrade()
                            assert(ws, err)
                            wait_trigger_send()
                            -- Trigger write-side error so reader exits without terminal while last-frame is queued.
                            ws:send("fail")
                            req.cancel:wait()
                            local data, cerr = ws:recv()
                            assert(data == "last-frame", "expected last-frame, got: " .. tostring(cerr))
                            -- Process last frame within close_grace_ms (500ms); must not be aborted before next recv().
                            sleep_ms(60)
                            local next_data, next_err = ws:recv()
                            assert(next_data == nil, "expected closed on next recv")
                            report_last_frame_done(data, next_err or "")
                            return nil
                        end
                    }
                "#,
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            let mut pushed = std::pin::pin!(hooks.on_inbound_push.notified());
            pushed.as_mut().enable();
            ws.send(ClientWsMsg::Text("last-frame".into())).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), pushed)
                .await
                .expect("last-frame must be queued in inbound before write failure");

            hooks.fail_ws_writes.store(true, std::sync::atomic::Ordering::Release);
            let _ = trigger_send_tx.send(());

            let (msg, why) = tokio::time::timeout(Duration::from_secs(3), done_rx)
                .await
                .expect("last-frame processing >20ms must complete before next recv observes close")
                .unwrap();
            assert_eq!(msg, "last-frame");
            assert!(why.contains("closed"), "unexpected close reason: {why}");

            drop(ws);
            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn stalled_request_body_closes_connection_when_client_unread_large_response() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));

            lua.globals()
                .set(
                    "notify_stall_started",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = started_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let (srv, hooks) = start_serve_with_hooks(
                &lua,
                r#"
                    {
                        max_connections = 1,
                        max_concurrency = 1,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            notify_stall_started()
                            req.cancel:wait()
                            return { status = 200, body = string.rep("x", 8 * 1024 * 1024) }
                        end
                    }
                "#,
            )
            .await;

            let addr: String = srv.call_method("addr", ()).unwrap();
            let mut stalled_notified = std::pin::pin!(hooks.on_duplex_stalled.notified());
            stalled_notified.as_mut().enable();

            // Client sends >64 KiB body, keeps TCP socket open, and never reads the response.
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            let body = vec![b'a'; 128 * 1024];
            let header = format!("POST /stall HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n\r\n", body.len());
            stream.write_all(header.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            stream.flush().await.unwrap();

            tokio::time::timeout(Duration::from_secs(3), started_rx).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(3), stalled_notified).await.expect("64 KiB duplex must saturate");

            // Connection task must close the HTTP connection on conn_cancel and release permits
            // even while the client keeps `stream` open and unread.
            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("permits must be released even when client never reads large response")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            drop(stream);
            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn close_grace_ms_validation_and_timeout_aborts_stuck_ws_handler() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (srv_bad, err): (Option<mlua::AnyUserData>, Option<String>) = lua
                .load(r#"return mare.http.serve { close_grace_ms = -1, handler = function() return nil end }"#)
                .eval_async()
                .await
                .unwrap();
            assert!(srv_bad.is_none());
            assert!(err.as_deref().unwrap_or("").contains("close_grace_ms"));

            let (frame_rx_tx, frame_rx_rx) = oneshot::channel::<()>();
            let frame_rx_tx = Arc::new(std::sync::Mutex::new(Some(frame_rx_tx)));
            lua.globals()
                .set(
                    "notify_ws_frame_received",
                    lua.create_function(move |_, ()| {
                        if let Some(tx) = frame_rx_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "hang_after_frame",
                    lua.create_async_function(|_, ()| async move {
                        std::future::pending::<()>().await;
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        max_connections = 1,
                        max_concurrency = 1,
                        close_grace_ms = 60,
                        handler = function(req)
                            if req.path == "/ping" then
                                return { status = 200, body = "ok" }
                            end
                            local ws, uerr = req:upgrade()
                            assert(ws, uerr)
                            local msg = ws:recv()
                            assert(msg == "hello")
                            notify_ws_frame_received()
                            hang_after_frame()
                            return nil
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);
            ws.send(ClientWsMsg::Text("hello".into())).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), frame_rx_rx).await.unwrap().unwrap();

            ws.send(ClientWsMsg::Close(None)).await.unwrap();
            drop(ws);

            let ping = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("stuck WS handler must be aborted when close_grace_ms expires")
                .unwrap();
            assert_eq!(ping.status(), 200);
            assert_eq!(ping.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}
