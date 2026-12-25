//! `mare.http.websocket` takes the `mare.http` proxy route from the environment. The env
//! counterpart of Codex websocket-client/src/dialer_tests.rs:217-237.

use super::*;

/// A loopback WebSocket server that echoes text frames and counts its TCP connections.
async fn ws_echo() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use futures_util::{SinkExt, StreamExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = accepted.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else { return };
                while let Some(Ok(m)) = ws.next().await {
                    if m.is_text() && ws.send(m).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, accepted)
}

/// `HTTP_PROXY` tunnels a `ws://` connection with CONNECT, `NO_PROXY` sends it direct,
/// `HTTPS_PROXY` tunnels `wss://` but not `ws://`, and a SOCKS `ALL_PROXY` is a clear error that
/// opens no connection at all when it is the proxy the connection would use.
#[tokio::test]
async fn websocket_follows_the_proxy_environment() {
    local(async {
        let mut env = TestEnv::new().await;
        let (ws_port, accepted) = ws_echo().await;
        let (proxy_port, seen) = upstream_proxy();
        let h = env.host().no_session().build().await;
        global(&h, "WS_URL", format!("ws://127.0.0.1:{ws_port}/"));
        let echo = r#"
            local ok, e = pcall(function()
                local c = mare.http.websocket({ url = WS_URL, proxy = WS_PROXY })
                c:send("hi")
                return c:recv({ idle_ms = 5000 })
            end)
            return tostring(ok) .. ":" .. tostring(e)
        "#;
        let connections = || accepted.load(std::sync::atomic::Ordering::SeqCst);

        env.set_var("HTTP_PROXY", format!("http://127.0.0.1:{proxy_port}"));
        assert_eq!(eval::<String>(&h, echo).await, "true:hi");
        assert_eq!(seen.lock().unwrap().clone(), [format!("CONNECT 127.0.0.1:{ws_port} HTTP/1.1")]);
        assert_eq!(connections(), 1);

        env.set_var("NO_PROXY", "127.0.0.1");
        assert_eq!(eval::<String>(&h, echo).await, "true:hi");
        assert_eq!(seen.lock().unwrap().len(), 1, "NO_PROXY must bypass the proxy");
        assert_eq!(connections(), 2);

        env.set_var("NO_PROXY", "");
        env.set_var("HTTP_PROXY", "");
        env.set_var("HTTPS_PROXY", format!("http://127.0.0.1:{proxy_port}"));
        assert_eq!(eval::<String>(&h, echo).await, "true:hi");
        assert_eq!(seen.lock().unwrap().len(), 1, "ws:// must not take HTTPS_PROXY");
        assert_eq!(connections(), 3);
        // TLS to the plain echo server fails; the CONNECT shows wss:// took HTTPS_PROXY
        global(&h, "WS_URL", format!("wss://127.0.0.1:{ws_port}/"));
        let err = eval::<String>(&h, echo).await;
        assert!(err.starts_with("false:"), "{err}");
        assert_eq!(seen.lock().unwrap()[1..], [format!("CONNECT 127.0.0.1:{ws_port} HTTP/1.1")]);
        assert_eq!(connections(), 4);

        env.set_var("HTTPS_PROXY", "");
        env.set_var("ALL_PROXY", "socks5://127.0.0.1:1");
        let err = eval::<String>(&h, echo).await;
        assert!(err.starts_with("false:") && err.contains("SOCKS proxies are not supported"), "{err}");
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(connections(), 4, "a SOCKS proxy must not turn into a direct connection");

        // #1199: next to that SOCKS ALL_PROXY, ws:// takes HTTP_PROXY and never reads ALL_PROXY
        global(&h, "WS_URL", format!("ws://127.0.0.1:{ws_port}/"));
        env.set_var("HTTP_PROXY", format!("http://127.0.0.1:{proxy_port}"));
        assert_eq!(eval::<String>(&h, echo).await, "true:hi");
        assert_eq!(seen.lock().unwrap().len(), 3);

        // an explicit `proxy` turns the environment's proxies off, so that SOCKS value is not judged
        env.set_var("HTTP_PROXY", "");
        global(&h, "WS_PROXY", format!("http://127.0.0.1:{proxy_port}"));
        assert_eq!(eval::<String>(&h, echo).await, "true:hi");
        assert_eq!(seen.lock().unwrap().len(), 4);
        h.shutdown().await;
    })
    .await
}
