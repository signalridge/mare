use super::*;
use crate::http::tests::read_http_request;

/// Answer every request with `403 Forbidden` and the given `WWW-Authenticate` header.
async fn forbidden_server(www_authenticate: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let _ = read_http_request(&mut sock).await;
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nWWW-Authenticate: {www_authenticate}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    (port, task)
}

async fn post_ping(port: u16) -> StreamableHttpError<reqwest::Error> {
    let guard = ReplyGuard::new(crate::http::build_client(crate::http::base_builder().unwrap()).unwrap());
    let msg: rmcp::model::ClientJsonRpcMessage =
        serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"ping"})).unwrap();
    match guard.post_message(format!("http://127.0.0.1:{port}/mcp").into(), msg, None, None, HashMap::new()).await {
        Ok(_) => panic!("a 403 must fail the request"),
        Err(e) => e,
    }
}

#[tokio::test]
async fn forbidden_with_a_non_scope_challenge_is_not_insufficient_scope() {
    for header in [r#"Bearer error="invalid_token""#, r#"Bearer realm="mcp""#, "Basic realm=\"x\""] {
        let (port, task) = forbidden_server(header).await;
        let err = post_ping(port).await;
        task.abort();
        assert!(!matches!(err, StreamableHttpError::InsufficientScope(_)), "{header}: {err:?}");
        assert!(err.to_string().contains("403"), "{header}: {err}");
    }
}

#[tokio::test]
async fn forbidden_with_insufficient_scope_stays_insufficient_scope() {
    for header in [
        r#"Bearer error="insufficient_scope", scope="files:write""#,
        r#"Bearer realm="mcp", error=insufficient_scope, scope="files:write""#,
    ] {
        let (port, task) = forbidden_server(header).await;
        let err = post_ping(port).await;
        task.abort();
        match err {
            StreamableHttpError::InsufficientScope(e) => {
                assert_eq!(e.required_scope.as_deref(), Some("files:write"), "{header}")
            }
            other => panic!("{header}: expected InsufficientScope, got {other:?}"),
        }
    }
}

/// Answer every request with the given HTTP status line.
async fn status_server(status: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let _ = read_http_request(&mut sock).await;
            let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    (port, task)
}

#[tokio::test]
async fn reply_post_404_with_session_id_maps_to_session_expired() {
    let (port, task) = status_server("404 Not Found").await;
    let guard = ReplyGuard::new(crate::http::build_client(crate::http::base_builder().unwrap()).unwrap());
    let reply_msg: rmcp::model::ClientJsonRpcMessage =
        serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":7,"result":{"action":"accept"}})).unwrap();
    let uri: Arc<str> = format!("http://127.0.0.1:{port}/mcp").into();

    let with_session = guard
        .post_message(uri.clone(), reply_msg.clone(), Some(Arc::from("sess-1")), None, HashMap::new())
        .await
        .unwrap_err();
    assert!(
        matches!(with_session, StreamableHttpError::SessionExpired),
        "404 with session_id must map to SessionExpired, got: {with_session:?}"
    );

    let without_session = guard.post_message(uri, reply_msg, None, None, HashMap::new()).await.unwrap_err();
    assert!(
        matches!(without_session, StreamableHttpError::UnexpectedServerResponse(_)),
        "404 without session_id must stay UnexpectedServerResponse, got: {without_session:?}"
    );
    task.abort();
}

#[tokio::test]
async fn http_client_keeps_custom_headers_on_same_origin_redirect() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(StdMutex::new(Vec::<String>::new()));
    let seen_srv = seen.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let req = read_http_request(&mut sock).await;
            let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
            let resp = if path == "/start" {
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: /target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                seen_srv.lock().unwrap().push(req);
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            };
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let spec = Spec::parse(serde_json::json!({
        "name": "srv-same-origin",
        "url": format!("http://127.0.0.1:{port}/start"),
        "headers": { "X-API-Key": "secret-107" }
    }))
    .unwrap();
    let client = http_client(&spec).await.unwrap();
    let resp = client.post(format!("http://127.0.0.1:{port}/start")).send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let captured = seen.lock().unwrap().clone();
    assert_eq!(captured.len(), 1, "expected one request on same-origin target");
    assert!(
        captured[0].to_ascii_lowercase().contains("x-api-key: secret-107"),
        "same-origin redirect must keep custom credential header, got:\n{}",
        captured[0]
    );
    task.abort();
}

#[tokio::test]
async fn http_client_blocks_cross_origin_redirect_without_leaking_custom_headers() {
    use tokio::io::AsyncWriteExt;

    let target_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let target_port = target_listener.local_addr().unwrap().port();
    let leaked = Arc::new(StdMutex::new(Vec::<String>::new()));
    let leaked_srv = leaked.clone();
    let target_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = target_listener.accept().await else { break };
            let req = read_http_request(&mut sock).await;
            leaked_srv.lock().unwrap().push(req);
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
        }
    });

    let origin_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let origin_port = origin_listener.local_addr().unwrap().port();
    let origin_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = origin_listener.accept().await else { break };
            let req = read_http_request(&mut sock).await;
            let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
            let resp = if path == "/chain" {
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: /hop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:{target_port}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            };
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let spec = Spec::parse(serde_json::json!({
        "name": "srv-cross-origin",
        "url": format!("http://127.0.0.1:{origin_port}/mcp"),
        "headers": { "X-API-Key": "secret-107" }
    }))
    .unwrap();
    let client = http_client(&spec).await.unwrap();

    for path in ["/mcp", "/chain"] {
        let err = client
            .post(format!("http://127.0.0.1:{origin_port}{path}"))
            .send()
            .await
            .expect_err("cross-origin redirect must be blocked");
        assert!(
            format!("{err:?}").contains("cross-origin redirect blocked"),
            "expected cross-origin redirect error for {path}, got: {err:?}"
        );
    }
    assert!(
        leaked.lock().unwrap().is_empty(),
        "cross-origin server must never receive custom credential headers: {:?}",
        leaked.lock().unwrap()
    );
    origin_task.abort();
    target_task.abort();
}

async fn status_body_server(
    status: &'static str,
    content_type: &'static str,
    body: String,
) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let _ = read_http_request(&mut sock).await;
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
        }
    });
    (port, task)
}

async fn paused_status_body_server(
    status: &'static str,
    content_type: &'static str,
    body: String,
    prefix_len: usize,
) -> (u16, tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let prefix = body[..prefix_len].to_owned();
    let suffix = body[prefix_len..].to_owned();
    let (prefix_sent_tx, prefix_sent_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else { return };
        let _ = read_http_request(&mut sock).await;
        let headers = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            prefix.len() + suffix.len()
        );
        if sock.write_all(headers.as_bytes()).await.is_err() || sock.write_all(prefix.as_bytes()).await.is_err() {
            let _ = prefix_sent_tx.send(());
            return;
        }
        let _ = sock.flush().await;
        let _ = prefix_sent_tx.send(());
        let _ = release_rx.await;
        let _ = sock.write_all(suffix.as_bytes()).await;
    });
    (port, prefix_sent_rx, release_tx, task)
}

#[tokio::test]
async fn legacy_http_400_expiry_maps_for_session_request() {
    use rmcp::transport::streamable_http_client::StreamableHttpResponseLimits;

    let guard = ReplyGuard::new(crate::http::build_client(crate::http::base_builder().unwrap()).unwrap());
    let request = serde_json::from_value(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "echo", "arguments": {}}
    }))
    .unwrap();
    let body =
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"Bad Request: No valid session ID provided"}}"#;
    let (port, task) = status_body_server("400 Bad Request", "application/json", body.to_string()).await;
    let uri = format!("http://127.0.0.1:{port}/mcp").into();
    let error = guard
        .post_message_with_response_limits(
            uri,
            request,
            Some(Arc::from("stale-session-id")),
            None,
            HashMap::new(),
            StreamableHttpResponseLimits::default(),
        )
        .await
        .unwrap_err();
    task.abort();
    assert!(matches!(error, StreamableHttpError::SessionExpired), "{error:?}");
}

#[tokio::test]
async fn unrelated_http_400_and_ineligible_requests_do_not_expire_session() {
    use rmcp::transport::streamable_http_client::StreamableHttpResponseLimits;

    let guard = ReplyGuard::new(crate::http::build_client(crate::http::base_builder().unwrap()).unwrap());
    let request = |method: &str| {
        serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": {}
        }))
        .unwrap()
    };
    let expiry =
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"Bad Request: No valid session ID provided"}}"#;
    let cases = [
        (
            "invalid params",
            "400 Bad Request",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Bad Request: invalid tool arguments"}}"#,
            request("tools/call"),
            Some(Arc::from("active-session-id")),
        ),
        (
            "invalid request code",
            "400 Bad Request",
            "application/json",
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Bad Request: No valid session ID provided"}}"#,
            request("tools/call"),
            Some(Arc::from("active-session-id")),
        ),
        (
            "correlated session error",
            "400 Bad Request",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"Bad Request: No valid session ID provided"}}"#,
            request("tools/call"),
            Some(Arc::from("active-session-id")),
        ),
        (
            "unrecognized message",
            "400 Bad Request",
            "application/json",
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"Bad Request: Missing session ID"}}"#,
            request("tools/call"),
            Some(Arc::from("active-session-id")),
        ),
        ("missing session header", "400 Bad Request", "application/json", expiry, request("tools/call"), None),
        (
            "initialize request",
            "400 Bad Request",
            "application/json",
            expiry,
            serde_json::from_value(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}
                }
            }))
            .unwrap(),
            Some(Arc::from("active-session-id")),
        ),
        (
            "notification",
            "400 Bad Request",
            "application/json",
            expiry,
            serde_json::from_value(serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
                "params": {}
            }))
            .unwrap(),
            Some(Arc::from("active-session-id")),
        ),
        (
            "correlated HTTP 200 error",
            "200 OK",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"Bad Request: No valid session ID provided"}}"#,
            request("tools/call"),
            Some(Arc::from("active-session-id")),
        ),
    ];

    for (label, status, content_type, body, message, session_id) in cases {
        let (port, task) = status_body_server(status, content_type, body.to_string()).await;
        let uri = format!("http://127.0.0.1:{port}/mcp").into();
        let response = guard
            .post_message_with_response_limits(
                uri,
                message,
                session_id,
                None,
                HashMap::new(),
                StreamableHttpResponseLimits::default(),
            )
            .await;
        task.abort();
        let error = match response {
            Ok(StreamableHttpPostResponse::Json(rmcp::model::ServerJsonRpcMessage::Error(error), _)) => error,
            other => panic!("{label} must preserve its original JSON-RPC error: {other:?}"),
        };
        let actual = serde_json::to_value(error).expect("serialize preserved JSON-RPC error");
        let expected: serde_json::Value = serde_json::from_str(body).expect("parse expected JSON-RPC error");
        assert_eq!(actual["id"], expected["id"], "{label} must preserve the error ID");
        assert_eq!(actual["error"]["code"], expected["error"]["code"], "{label} must preserve the error code");
        assert_eq!(actual["error"]["message"], expected["error"]["message"], "{label} must preserve the error message");
    }
}

#[tokio::test]
async fn post_message_with_response_limits_forwards_error_body_limit() {
    use rmcp::transport::streamable_http_client::StreamableHttpResponseLimits;

    let guard = ReplyGuard::new(crate::http::build_client(crate::http::base_builder().unwrap()).unwrap());
    let message = serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"ping"})).unwrap();
    let body = serde_json::json!({"detail": "x".repeat(1024)}).to_string();
    let limit = 64;
    let (port, prefix_sent, release, server) =
        paused_status_body_server("401 Unauthorized", "application/json", body, limit + 1).await;
    let mut limits = StreamableHttpResponseLimits::default();
    limits.max_error_response_size = limit;
    let uri = format!("http://127.0.0.1:{port}/mcp").into();
    let request = tokio::spawn(async move {
        guard.post_message_with_response_limits(uri, message, None, None, HashMap::new(), limits).await
    });
    tokio::time::timeout(Duration::from_secs(2), prefix_sent).await.unwrap().unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), request).await;
    let _ = release.send(());
    server.abort();
    let response = result.expect("the configured diagnostic limit must be forwarded to rmcp").unwrap();
    assert!(matches!(response, Err(StreamableHttpError::UnexpectedServerResponse(_))));
}

#[tokio::test]
async fn read_http_request_handles_fragmented_headers_and_body() {
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

    struct FragmentedReader {
        chunks: &'static [&'static [u8]],
        idx: usize,
    }

    impl AsyncRead for FragmentedReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(&chunk) = self.chunks.get(self.idx) {
                self.idx += 1;
                buf.put_slice(chunk);
            }
            Poll::Ready(Ok(()))
        }
    }

    const CHUNKS: &[&[u8]] = &[
        b"POST /target HTTP/1.1\r\nHost: 127.0.0.1\r\n",
        b"X-API-Key: secret-107\r\n",
        b"Content-Length: 11\r\n\r\nhello ",
        b"world",
    ];

    // A single `read` deterministically misses headers and body across chunk boundaries.
    let mut single_reader = FragmentedReader { chunks: CHUNKS, idx: 0 };
    let mut single_buf = [0u8; 8192];
    let n = single_reader.read(&mut single_buf).await.unwrap();
    let single_req = String::from_utf8_lossy(&single_buf[..n]);
    assert!(!single_req.contains("X-API-Key"), "single read must not see split headers: {single_req:?}");
    assert!(!single_req.contains("hello world"), "single read must not see body: {single_req:?}");

    // `read_http_request` loops until headers (`\r\n\r\n`) and full `Content-Length` body arrive.
    let mut full_reader = FragmentedReader { chunks: CHUNKS, idx: 0 };
    let captured = read_http_request(&mut full_reader).await;
    assert!(captured.contains("X-API-Key: secret-107"), "missing header in:\n{captured}");
    assert!(captured.ends_with("\r\n\r\nhello world"), "missing full body in:\n{captured}");
}
