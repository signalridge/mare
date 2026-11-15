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

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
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
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
            assert_eq!(resp.status(), 101);

            for i in 0..super::WS_QUEUE_CAPACITY {
                ws.send(ClientWsMsg::Text(format!("msg-{i}").into())).await.unwrap();
            }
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
async fn ws_capacity_plus_one_blocked_send_disconnect_releases_cancel_and_permit() {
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

            // Fill the inbound queue (64) plus 1 extra message (65th) without Lua draining.
            for i in 0..=super::WS_QUEUE_CAPACITY {
                ws.send(ClientWsMsg::Text(format!("msg-{i}").into())).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(cancelled_rx.try_recv().is_err(), "WS should still be open while 65th message blocks");

            // Ping/Pong still works while the 65th message is blocked waiting for queue space.
            ws.send(ClientWsMsg::Ping(b"alive".to_vec().into())).await.unwrap();
            let pong = tokio::time::timeout(Duration::from_secs(1), ws.next())
                .await
                .expect("WS stream must still be polled while in_tx is full")
                .unwrap()
                .unwrap();
            assert!(matches!(pong, ClientWsMsg::Pong(p) if p.as_ref() == b"alive"));

            // Disconnect and assert both req.cancel and the max_connections=1 permit are released.
            ws.close(None).await.unwrap();

            tokio::time::timeout(Duration::from_secs(3), &mut cancelled_rx)
                .await
                .expect("WS req.cancel should be cancelled promptly after disconnect")
                .unwrap();

            let resp = tokio::time::timeout(Duration::from_secs(3), reqwest::get(format!("http://{addr}/ping")))
                .await
                .expect("conn_sem permit should be released promptly after WS disconnect")
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.text().await.unwrap(), "ok");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}
