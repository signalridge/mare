//! WEB2–WEB4 integration tests (contracts, host listener security, static assets `web = { dir }`,
//! and RPC over WebSocket).

use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

use crate::common::*;

fn parse_contracts() -> std::collections::BTreeMap<String, mare_kernel::ServiceContract> {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
    mare_kernel::contracts::parse_contracts(&lua, value).unwrap()
}

async fn raw_http_request(addr: std::net::SocketAddr, req: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).to_string()
}

#[test]
fn web2_webserver_contract_exists_with_api_unification_shapes() {
    let contracts = parse_contracts();
    let ws = contracts.get("webserver").expect("`webserver` service contract must exist");
    for name in ["get", "list_routes", "list_assets", "register_route", "register_assets"] {
        assert!(ws.methods.contains_key(name), "webserver.{name} missing from contract");
    }
    assert_eq!(ws.methods["get"].access, mare_kernel::contracts::Access::Peer);
    assert_eq!(ws.methods["list_routes"].access, mare_kernel::contracts::Access::Peer);
    assert_eq!(ws.methods["list_assets"].access, mare_kernel::contracts::Access::Peer);
    assert_eq!(ws.methods["register_route"].access, mare_kernel::contracts::Access::Primary);
    assert!(ws.methods["register_route"].registration);
    assert_eq!(ws.methods["register_assets"].access, mare_kernel::contracts::Access::Primary);
    assert!(ws.methods["register_assets"].registration);

    for (mname, spec) in &ws.methods {
        let text = serde_json::to_string(&spec.result).unwrap();
        assert!(!text.contains("\"ok\""), "webserver.{mname} result must not use ok boolean");
        assert!(!text.contains("\"handle\""), "webserver.{mname} result must not use handle");
    }
}

#[tokio::test]
async fn web2_3_4_cli_listener_auth_assets_and_ws_rpc_lifecycle() {
    let env = TestEnv::new().await;

    // 1. Refuse wildcard / unencrypted non-loopback / disabled token at CLI startup.
    let bad_wildcard = mare_cmd()
        .env("MARE_HOME", env.home.path())
        .args(["--rpc", "--no-plugins", "--web-listen", "0.0.0.0:0"])
        .current_dir(&env.cwd)
        .output()
        .unwrap();
    assert!(!bad_wildcard.status.success(), "wildcard bind must be refused");

    let bad_plain_remote = mare_cmd()
        .env("MARE_HOME", env.home.path())
        .args(["--rpc", "--no-plugins", "--web-listen", "192.0.2.10:0"])
        .current_dir(&env.cwd)
        .output()
        .unwrap();
    assert!(!bad_plain_remote.status.success(), "non-loopback bind without TLS/plain_http must be refused");

    // 2. Write a plugin package with `web = { dir = "public" }` (WEB3).
    let pkg_dir = env.work.path().join(".mare/plugins/demo-web");
    std::fs::create_dir_all(pkg_dir.join("public")).unwrap();
    std::fs::write(pkg_dir.join("public/index.html"), "<html>ok</html>").unwrap();
    std::fs::write(
        pkg_dir.join("init.lua"),
        r#"
return {
  name = "demo-web",
  web = { dir = "public", prefix = "/ui" },
  apply = function(_ctx) end,
}
"#,
    )
    .unwrap();

    // 3. Start `mare --rpc --approve --web-listen 127.0.0.1:0` with faux model.
    let mut child = mare_cmd()
        .env("MARE_HOME", env.home.path())
        .args(["--rpc", "--approve", "--no-session", "--model", "faux/echo", "--web-listen", "127.0.0.1:0"])
        .current_dir(&env.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut url_with_token = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let mut line = String::new();
        if stderr.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if let Some(pos) = line.find("http://127.0.0.1:") {
            let candidate = line[pos..].trim().to_string();
            if candidate.contains("?token=") {
                url_with_token = Some(candidate);
                break;
            }
        }
    }
    // Keep draining stderr in background so pipe never backpressures the child.
    std::thread::spawn(move || {
        let mut line = String::new();
        while stderr.read_line(&mut line).unwrap_or(0) > 0 {
            line.clear();
        }
    });
    let _stdout = child.stdout.take();
    let url = url_with_token.expect("webserver must print http://127.0.0.1:<port>/?token=...");
    let (base, token) = url.split_once("/?token=").unwrap();
    let host_port = base.strip_prefix("http://").unwrap();
    let addr: std::net::SocketAddr = host_port.parse().unwrap();

    // /readyz works without token
    let readyz =
        raw_http_request(addr, &format!("GET /readyz HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"))
            .await;
    assert!(readyz.starts_with("HTTP/1.1 200"), "readyz failed: {readyz}");

    // Unauthenticated asset GET fails 401
    let unauth = raw_http_request(
        addr,
        &format!("GET /ui/index.html HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(unauth.starts_with("HTTP/1.1 401"), "unauthenticated GET must fail 401: {unauth}");

    // Cross-site Origin, Origin: null, Sec-Fetch-Site: cross-site, and DNS-rebinding Host rejected 403
    let bad_host = raw_http_request(
        addr,
        &format!("GET /readyz HTTP/1.1\r\nHost: evil.example:{}\r\nConnection: close\r\n\r\n", addr.port()),
    )
    .await;
    assert!(bad_host.starts_with("HTTP/1.1 403"), "DNS-rebinding Host must fail 403: {bad_host}");

    let bad_origin = raw_http_request(
        addr,
        &format!(
            "GET /ui/index.html HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nOrigin: http://evil.example\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(bad_origin.starts_with("HTTP/1.1 403"), "cross-origin must fail 403: {bad_origin}");

    let null_origin = raw_http_request(
        addr,
        &format!(
            "GET /ui/index.html HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nOrigin: null\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(null_origin.starts_with("HTTP/1.1 403"), "Origin: null must fail 403: {null_origin}");

    let cross_site = raw_http_request(
        addr,
        &format!(
            "GET /ui/index.html HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nSec-Fetch-Site: cross-site\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(cross_site.starts_with("HTTP/1.1 403"), "Sec-Fetch-Site: cross-site must fail 403: {cross_site}");

    // ?token= exchanges for HttpOnly SameSite=Strict cookie + 303 strip
    let exchange = raw_http_request(
        addr,
        &format!("GET /ui/index.html?token={token} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(exchange.starts_with("HTTP/1.1 303"), "token exchange must 303: {exchange}");
    assert!(exchange.contains("HttpOnly") && exchange.contains("SameSite=Strict"), "cookie flags missing: {exchange}");

    // Path traversal rejected
    let traversal = raw_http_request(
        addr,
        &format!(
            "GET /ui/%2e%2e/%2e%2e/etc/passwd HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        traversal.starts_with("HTTP/1.1 400") || traversal.starts_with("HTTP/1.1 404"),
        "traversal must be blocked: {traversal}"
    );

    // Authorized asset served
    let asset = raw_http_request(
        addr,
        &format!("GET /ui/index.html HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(asset.starts_with("HTTP/1.1 200") && asset.contains("<html>ok</html>"), "asset failed: {asset}");

    // WebSocket RPC over /rpc with bearer token
    let ws_url = format!("ws://{host_port}/rpc?token={token}");
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.expect("WS connect failed");
    ws.send(Message::Text(
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let init_frame = ws.next().await.unwrap().unwrap();
    let init_json: Value = serde_json::from_str(init_frame.to_text().unwrap()).unwrap();
    assert_eq!(init_json["id"], 1);
    assert!(init_json["result"]["capabilities"]["methods"].as_array().unwrap().iter().any(|m| m == "webserver.get"));

    // Binary frame must close with 1003
    ws.send(Message::Binary(vec![1, 2, 3].into())).await.unwrap();
    let close_msg = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
    match close_msg {
        Message::Close(Some(cf)) => assert_eq!(u16::from(cf.code), 1003, "binary frame must close with 1003"),
        other => panic!("expected Close(1003), got {other:?}"),
    }

    // Disconnecting WS client must NOT kill the host process!
    assert!(child.try_wait().unwrap().is_none(), "WS disconnect must not kill host process");

    // Cleanly shut down host process via stdin close.
    drop(ws);
    drop(_stdout);
    drop(child.stdin.take());
    let status =
        tokio::time::timeout(Duration::from_secs(15), tokio::task::spawn_blocking(move || child.wait().unwrap()))
            .await
            .unwrap()
            .unwrap();
    assert!(status.success(), "child exited cleanly: {status:?}");
}
