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
            assert!(
                resp.headers()
                    .get("content-type")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("text/event-stream")
            );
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

            let r_evil = raw_request(&addr, b"GET / HTTP/1.1\r\nHost: evil.com:8080\r\nConnection: close\r\n\r\n").await;
            assert!(r_evil.starts_with("HTTP/1.1 403"), "expected 403, got: {r_evil}");

            let r_sub = raw_request(
                &addr,
                b"GET / HTTP/1.1\r\nHost: localhost.evil.com\r\nConnection: close\r\n\r\n",
            )
            .await;
            assert!(r_sub.starts_with("HTTP/1.1 403"), "expected 403, got: {r_sub}");

            let r_missing = raw_request(&addr, b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n").await;
            assert!(r_missing.starts_with("HTTP/1.1 403"), "expected 403, got: {r_missing}");

            let r_ok = raw_request(
                &addr,
                b"GET / HTTP/1.1\r\nHost: localhost:9999\r\nConnection: close\r\n\r\n",
            )
            .await;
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

            let r2 = client
                .get(format!("http://{addr}/"))
                .header("authorization", "Bearer wrong")
                .send()
                .await
                .unwrap();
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
