//! Unit and in-process integration tests for host HTTP/WebSocket serving (`web/mod.rs`, `web/tls.rs`,
//! `web/ws_rpc.rs`, `mare_host::web_registry`, TLS, WS keepalive/1013/4001).

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mare_binding::http_serve::rotate_host_token_at;
use mare_host::HostOptions;
use rustls::ClientConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::serve::serve_manager;
use super::tests::{HOST_LOCK, read_reply, rpc_read, rpc_send};
use super::*;
use crate::web::start_host_webserver;

const TEST_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----\n\
MIIBmzCCAUGgAwIBAgIUY2XHHrDJOCqlk2plJQUotxQ2iQswCgYIKoZIzj0EAwIw\n\
FDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTEyMDA2MDc1MloYDzIxMjYxMDI3\n\
MDYwNzUyWjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjO\n\
PQMBBwNCAAT+wpm6j63AKDedpV/dsGUcH2rxqmbrr8PrhtZzsNvH0LEFdpNZ2EJU\n\
rl31IZpEyp+vsQ6SDxGexBQ+HlUJb4a8o28wbTAdBgNVHQ4EFgQUa8a4CjyIzehc\n\
wydT+fI6E7KuGPIwHwYDVR0jBBgwFoAUa8a4CjyIzehcwydT+fI6E7KuGPIwDwYD\n\
VR0TAQH/BAUwAwEB/zAaBgNVHREEEzARgglsb2NhbGhvc3SHBH8AAAEwCgYIKoZI\n\
zj0EAwIDSAAwRQIhAMVMiH8sCxdCwgzL0zfG2wnN2FHqE6zje2npK1aD90/eAiAN\n\
KOd8+uWby0guUH0h+9bNr1M++lbUpnnG/SRCE6xETg==\n\
-----END CERTIFICATE-----\n";

const TEST_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----\n\
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgt0wVXsS5Wlfji/RQ\n\
64q2c4W7w4lhQelZ1XaR67ULhuShRANCAAT+wpm6j63AKDedpV/dsGUcH2rxqmbr\n\
r8PrhtZzsNvH0LEFdpNZ2EJUrl31IZpEyp+vsQ6SDxGexBQ+HlUJb4a8\n\
-----END PRIVATE KEY-----\n";

#[derive(Debug)]
struct AcceptAnyTestCert;

impl ServerCertVerifier for AcceptAnyTestCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ECDSA_NISTP256_SHA256, rustls::SignatureScheme::RSA_PSS_SHA256]
    }
}

async fn setup_web_rpc(
    config: J,
) -> (
    tempfile::TempDir,
    tokio::sync::MutexGuard<'static, ()>,
    Rc<RpcRuntime>,
    BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
    tokio::task::JoinHandle<()>,
    String,
) {
    let guard = HOST_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let opts = HostOptions {
        cwd: dir.path().to_owned(),
        mode: mare_plugin::Mode::Rpc,
        config,
        load_init: false,
        project_trusted: true,
        args: json!({ "no_session": true }),
        no_user_plugins: true,
    };
    let manager = mare_host::HostManager::new();
    let rt = manager.create_session(opts.clone()).await.unwrap();
    let sid = rt.session_id.clone();
    let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(sid.clone()), false);

    let (client, server) = tokio::io::duplex(131072);
    let (sr, sw) = tokio::io::split(server);
    let (cr, cw) = tokio::io::split(client);
    let task = tokio::task::spawn_local(serve_manager(rpc.clone(), sr, sw, true, None, std::future::pending()));
    (dir, guard, rpc, BufReader::new(cr), cw, task, sid)
}

async fn raw_http_with_timeout(addr: SocketAddr, req: &str, timeout: Duration) -> String {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(timeout, s.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).to_string()
}

async fn raw_http(addr: SocketAddr, req: &str) -> String {
    raw_http_with_timeout(addr, req, Duration::from_secs(3)).await
}

async fn ws_next_text_matching<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>, needle: &str) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        match ws.next().await.unwrap().unwrap() {
            Message::Text(t) if t.contains(needle) => return t.to_string(),
            Message::Text(_) => {}
            Message::Ping(p) => ws.send(Message::Pong(p)).await.unwrap(),
            other => panic!("unexpected ws frame: {other:?}"),
        }
    }
}

#[tokio::test]
async fn web_route_register_dispatch_conflict_and_session_cleanup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid1) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": "test-static-token-0123456789abcdef",
                    "accept_partial": ["fs_host_protect"]
                }
            }))
            .await;

            let cfg = rpc.anchor_host().unwrap().config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": { "callbacks": true } }
                }),
            )
            .await;
            let init_r = read_reply(&mut cr, 1).await;
            assert!(init_r["error"].is_null(), "{init_r}");

            // Reserved & invalid route rejection
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "webserver.register_route",
                    "params": { "path": "/rpc", "callbacks": ["handle"] }
                }),
            )
            .await;
            let r2 = read_reply(&mut cr, 2).await;
            assert_eq!(r2["error"]["data"]["code"], "webserver.invalid_route", "{r2}");

            // Register POST /api/echo via contract + callback.call
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "webserver.register_route",
                    "params": { "path": "/api/echo", "method": "POST", "callbacks": ["handle"] }
                }),
            )
            .await;
            let r3 = read_reply(&mut cr, 3).await;
            let reg_id = r3["result"]["registration_id"].as_str().expect("registration_id").to_string();

            // Duplicate method+path returns webserver.route_conflict
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "webserver.register_route",
                    "params": { "path": "/api/echo", "method": "POST", "callbacks": ["handle"] }
                }),
            )
            .await;
            let r4 = read_reply(&mut cr, 4).await;
            assert_eq!(r4["error"]["data"]["code"], "webserver.route_conflict", "{r4}");

            // Inspect list_routes and register_assets/list_assets via webserver contract.
            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": 41, "method": "webserver.list_routes", "params": {} })).await;
            let routes_rep = read_reply(&mut cr, 41).await;
            assert!(
                routes_rep["result"]["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["path"] == "/api/echo"),
                "{routes_rep}"
            );

            let asset_dir = rpc.anchor_host().unwrap().cwd.join("pub-assets");
            std::fs::create_dir_all(&asset_dir).unwrap();
            std::fs::write(asset_dir.join("hello.txt"), "asset-ok").unwrap();
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 42,
                    "method": "webserver.register_assets",
                    "params": { "dir": "pub-assets", "prefix": "/pub" }
                }),
            )
            .await;
            let reg_asset_rep = read_reply(&mut cr, 42).await;
            let asset_reg_id = reg_asset_rep["result"]["registration_id"].as_str().unwrap().to_string();
            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": 43, "method": "webserver.list_assets", "params": {} })).await;
            let list_asset_rep = read_reply(&mut cr, 43).await;
            let pub_asset = list_asset_rep["result"]["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["prefix"] == "/pub")
                .unwrap_or_else(|| panic!("{list_asset_rep}"));
            assert_eq!(pub_asset["dir"], "pub-assets", "list_assets must expose safe relative dir: {pub_asset}");
            let asset_hit = raw_http(
                addr,
                &format!(
                    "GET /pub/hello.txt HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer test-static-token-0123456789abcdef\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(asset_hit.starts_with("HTTP/1.1 200") && asset_hit.contains("asset-ok"), "{asset_hit}");
            rpc_send(
                &mut cw,
                json!({ "jsonrpc": "2.0", "id": 44, "method": "registrations.release", "params": { "registration_id": asset_reg_id } }),
            )
            .await;
            assert!(read_reply(&mut cr, 44).await["error"].is_null());

            // Dispatch live HTTP request and answer callback.call on RPC client
            let req_text = format!(
                "POST /api/echo?x=1 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer test-static-token-0123456789abcdef\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
            );
            let http_fut = raw_http(addr, &req_text);
            let rpc_fut = async {
                loop {
                    let msg = rpc_read(&mut cr).await;
                    if msg["method"] == "callback.call" {
                        let req_arg = &msg["params"]["arguments"]["req"];
                        assert_eq!(req_arg["method"], "POST");
                        assert_eq!(req_arg["path"], "/api/echo");
                        assert_eq!(req_arg["query"]["x"], "1");
                        assert_eq!(req_arg["body"], "hello");
                        rpc_send(
                            &mut cw,
                            json!({
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "result": { "status": 201, "headers": { "x-custom": "ok" }, "body": "echo:hello" }
                            }),
                        )
                        .await;
                        break;
                    }
                }
            };
            let (http_resp, ()) = tokio::join!(http_fut, rpc_fut);
            assert!(http_resp.starts_with("HTTP/1.1 201"), "{http_resp}");
            assert!(http_resp.contains("x-custom: ok") && http_resp.contains("echo:hello"), "{http_resp}");

            // Release via registrations.release
            rpc_send(
                &mut cw,
                json!({ "jsonrpc": "2.0", "id": 5, "method": "registrations.release", "params": { "registration_id": reg_id } }),
            )
            .await;
            let r5 = read_reply(&mut cr, 5).await;
            assert!(r5["error"].is_null(), "{r5}");
            let after_release = raw_http(
                addr,
                &format!(
                    "POST /api/echo HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer test-static-token-0123456789abcdef\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(after_release.starts_with("HTTP/1.1 404"), "{after_release}");

            // Register a Lua route on session 1, create session 2, close session 1 -> session 1 route removed, listener stays alive!
            let rt1 = rpc.manager.session(&sid1).unwrap();
            let _disposer: mlua::Function = rt1
                .host
                .lua()
                .load(r#"return mare.webserver.register_route("test-lua", "/lua-hi", { method = "GET", handle = function(req) return { status = 200, body = "hi-lua:" .. req.path } end })"#)
                .eval()
                .unwrap();
            let hit = raw_http(
                addr,
                &format!(
                    "GET /lua-hi HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer test-static-token-0123456789abcdef\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(hit.starts_with("HTTP/1.1 200") && hit.contains("hi-lua:/lua-hi"), "{hit}");

            let _rt2 = rpc
                .manager
                .create_session(HostOptions {
                    cwd: rt1.host.cwd.clone(),
                    mode: mare_plugin::Mode::Rpc,
                    config: json!({ "model": "faux/echo", "plugins": { "permissions": { "enabled": false } } }),
                    load_init: false,
                    project_trusted: true,
                    args: json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(15), rpc.manager.close_session(&sid1))
                .await
                .expect("close_session timed out")
                .unwrap();
            let gone = raw_http(
                addr,
                &format!(
                    "GET /lua-hi HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer test-static-token-0123456789abcdef\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(gone.starts_with("HTTP/1.1 404"), "session close must drop its route: {gone}");
            let ready = raw_http(addr, &format!("GET /readyz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
            assert!(ready.starts_with("HTTP/1.1 200"), "host listener stays up after session 1 closes: {ready}");

            tokio::time::timeout(Duration::from_secs(10), srv.shutdown())
                .await
                .expect("srv.shutdown timed out");
            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .expect("serve_manager task timed out")
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), rpc.manager.shutdown_all())
                .await
                .expect("shutdown_all timed out");
        })
        .await;
}

#[tokio::test]
async fn web_tls_origin_owner_ws_and_keepalive_rotation() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let cert_path = dir.path().join("cert.pem");
            let key_path = dir.path().join("key.pem");
            let tok_path = dir.path().join("host-token");
            std::fs::write(&cert_path, TEST_CERT_PEM).unwrap();
            std::fs::write(&key_path, TEST_KEY_PEM).unwrap();
            let initial_tok = rotate_host_token_at(&tok_path).unwrap();

            // 1. Validate config rejections (`token = false`, mismatched TLS, wildcard, invalid trusted_hosts)
            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": initial_tok,
                        "trusted_hosts": ["remote.example.test"],
                        "tls_cert": cert_path,
                        "tls_key": key_path,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);

            assert!(start_host_webserver(&rpc, &json!({ "webserver": { "token": false } }), None).await.is_err());
            assert!(start_host_webserver(&rpc, &json!({ "webserver": { "tls_cert": cert_path } }), None).await.is_err());
            assert!(start_host_webserver(&rpc, &json!({ "webserver": { "trusted_hosts": ["bad/host"] } }), None).await.is_err());
            assert!(
                start_host_webserver(&rpc, &json!({ "webserver": { "host": "::ffff:0.0.0.0" } }), None)
                    .await
                    .is_err(),
                "unencrypted non-loopback unspecified bind without plain_http/TLS must be rejected"
            );
            let bad_pem = dir.path().join("bad.pem");
            std::fs::write(&bad_pem, "not-pem").unwrap();
            assert!(
                start_host_webserver(
                    &rpc,
                    &json!({ "webserver": { "tls_cert": bad_pem, "tls_key": key_path } }),
                    None,
                )
                .await
                .is_err()
            );

            let cfg = rt.host.config();
            let mut srv = crate::web::start_host_webserver_with_overrides(
                &rpc,
                &cfg,
                None,
                crate::web::WebTransportOverrides {
                    ws_ping_interval: Some(Duration::from_millis(50)),
                    ws_pong_timeout: Some(Duration::from_millis(80)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert!(srv.tls);
            let addr = srv.addr;

            // 2. Stage B TLS + `; Secure` cookie check
            let client_cfg = ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAnyTestCert))
                .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(client_cfg));
            let tcp = TcpStream::connect(addr).await.unwrap();
            let sni = ServerName::try_from("localhost").unwrap();
            let mut tls_stream = connector.connect(sni, tcp).await.unwrap();
            let req = format!("GET /readyz?token={initial_tok} HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n", addr.port());
            tls_stream.write_all(req.as_bytes()).await.unwrap();
            let mut resp_bytes = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(3), tls_stream.read_to_end(&mut resp_bytes)).await;
            let resp_str = String::from_utf8_lossy(&resp_bytes);
            assert!(resp_str.starts_with("HTTP/1.1 200"), "{resp_str}");

            // TLS mode must reject http:// Origin against https:// host authority (SF#5)
            let tcp_bad_scheme = TcpStream::connect(addr).await.unwrap();
            let mut tls_bad_scheme = connector.connect(ServerName::try_from("localhost").unwrap(), tcp_bad_scheme).await.unwrap();
            let bad_origin_req = format!(
                "GET /readyz HTTP/1.1\r\nHost: localhost:{}\r\nOrigin: http://localhost:{}\r\nConnection: close\r\n\r\n",
                addr.port(),
                addr.port()
            );
            tls_bad_scheme.write_all(bad_origin_req.as_bytes()).await.unwrap();
            let mut bad_scheme_bytes = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(3), tls_bad_scheme.read_to_end(&mut bad_scheme_bytes)).await;
            let bad_scheme_str = String::from_utf8_lossy(&bad_scheme_bytes);
            assert!(bad_scheme_str.starts_with("HTTP/1.1 403"), "http:// Origin on TLS must be 403: {bad_scheme_str}");

            // Check `; Secure` cookie on non-readyz token exchange over TLS
            let tcp2 = TcpStream::connect(addr).await.unwrap();
            let mut tls_stream2 = connector.connect(ServerName::try_from("localhost").unwrap(), tcp2).await.unwrap();
            let req2 = format!("GET /missing?token={initial_tok} HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n", addr.port());
            tls_stream2.write_all(req2.as_bytes()).await.unwrap();
            let mut r2_bytes = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(3), tls_stream2.read_to_end(&mut r2_bytes)).await;
            let r2_str = String::from_utf8_lossy(&r2_bytes);
            assert!(r2_str.starts_with("HTTP/1.1 303") && r2_str.contains("; Secure"), "{r2_str}");

            // 3. wss:// with `Host: remote.example.test:<port>` -> authenticated owner has full owner capabilities
            let mut ws_req = format!("wss://localhost:{}/rpc?token={initial_tok}", addr.port())
                .into_client_request()
                .unwrap();
            ws_req.headers_mut().insert(
                "host",
                http::HeaderValue::from_str(&format!("remote.example.test:{}", addr.port())).unwrap(),
            );
            let tcp3 = TcpStream::connect(addr).await.unwrap();
            let tls3 = connector.connect(ServerName::try_from("localhost").unwrap(), tcp3).await.unwrap();
            let (mut wss, _) = tokio_tungstenite::client_async(ws_req, tls3).await.unwrap();
            wss.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let init_txt = ws_next_text_matching(&mut wss, "").await;
            let init_v: J = serde_json::from_str(&init_txt).unwrap();
            let advertised = init_v["result"]["capabilities"]["methods"].as_array().unwrap();
            assert!(advertised.iter().any(|m| m == "workspace.set_trust"), "authenticated owner must see workspace.set_trust");
            assert!(advertised.iter().any(|m| m == "webserver.register_route"), "authenticated owner must see webserver.register_route");
            assert!(advertised.iter().any(|m| m == "webserver.get"));

            wss.send(Message::Text(json!({ "jsonrpc": "2.0", "id": 2, "method": "webserver.get", "params": {} }).to_string().into()))
                .await
                .unwrap();
            let get_msg = ws_next_text_matching(&mut wss, "").await;
            let gv: J = serde_json::from_str(&get_msg).unwrap();
            assert_eq!(gv["result"]["running"], true);
            assert_eq!(gv["result"]["tls"], true);

            wss.send(Message::Text(json!({ "jsonrpc": "2.0", "id": 3, "method": "services.list", "params": {} }).to_string().into()))
                .await
                .unwrap();
            let svc_list_txt = ws_next_text_matching(&mut wss, "").await;
            let svc_list: J = serde_json::from_str(&svc_list_txt).unwrap();
            let svcs = svc_list["result"]["data"].as_array().unwrap();
            let has_op = |svc: &str, m: &str| {
                svcs.iter()
                    .find(|s| s["name"] == svc)
                    .and_then(|s| s["methods"].get(m))
                    .is_some()
            };
            assert!(has_op("webserver", "get"));
            assert!(has_op("webserver", "register_route"));
            assert!(has_op("plugins", "install"));
            assert!(has_op("fs", "write"));
            assert!(has_op("ui", "send_editor"));
            assert!(has_op("commands", "register"));
            assert!(has_op("mcp", "connect"));
            assert!(has_op("web", "register_fetch"));

            // Ping / Pong keepalive timeout test: stop reading/replying -> server closes dead peer with 1008!
            tokio::time::sleep(Duration::from_millis(250)).await; // sleep-ok: verify server-initiated WS pong keepalive timeout fires
            let timed_out = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match wss.next().await {
                        Some(Ok(Message::Ping(_))) => {}
                        Some(Ok(Message::Close(cf))) => break cf.map(|c| u16::from(c.code)),
                        Some(Err(e)) => panic!("expected clean Close(1008), got err: {e}"),
                        None => panic!("expected Close(1008) before EOF"),
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(timed_out, Some(1008), "server must close unresponsive WS client with 1008 Policy");

            srv.shutdown().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn web_static_assets_fallback_traversal_symlink_and_pkg_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let site = dir.path().join("site");
    let outside = dir.path().join("secret.txt");
    std::fs::create_dir_all(&site).unwrap();
    std::fs::write(&outside, "secret-data").unwrap();
    std::fs::write(site.join("index.html"), "<h1>app</h1>").unwrap();
    std::fs::write(site.join("main.js"), "console.log(1);").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, site.join("escape.txt")).unwrap();

    // Test mare-plugin-manager [web] manifest parsing
    std::fs::write(
        dir.path().join("mare-plugin.toml"),
        "name = \"ui-pkg\"\n[web]\ndir = \"site\"\nprefix = \"/plugins\"\nfallback = \"index.html\"\n",
    )
    .unwrap();
    let manifest = mare_plugin_manager::manifest(dir.path()).unwrap().unwrap();
    let web_m = manifest.web.unwrap();
    assert_eq!(web_m.dir, "site");
    assert_eq!(web_m.prefix.as_deref(), Some("/plugins"));
    assert_eq!(web_m.fallback.as_deref(), Some("index.html"));

    let reg = mare_host::WebRegistry::new();
    let sid = std::rc::Rc::new(std::cell::RefCell::new(None));
    let asset_id = reg
        .register_assets(mare_host::web_registry::RegisterAssetsArgs {
            prefix: "/app",
            dir: &site,
            root_guard: None,
            index: Some("index.html"),
            fallback: Some("index.html"),
            host_id: 1,
            owner_session_id: sid,
            plugin: None,
            declarative: false,
        })
        .unwrap();

    match reg.resolve_asset("GET", "/app/main.js") {
        mare_host::AssetResolve::File { content_type, bytes, head_only, cache_control, etag, .. } => {
            assert_eq!(content_type, "application/javascript; charset=utf-8");
            assert_eq!(&bytes[..], b"console.log(1);");
            assert!(!head_only);
            assert_eq!(cache_control, "private, no-cache");
            assert!(etag.starts_with("\"sha256-") && etag.ends_with('"'));
        }
        other => panic!("unexpected resolve: {other:?}"),
    }
    match reg.resolve_asset("HEAD", "/app/") {
        mare_host::AssetResolve::File { content_type, head_only, .. } => {
            assert_eq!(content_type, "text/html; charset=utf-8");
            assert!(head_only);
        }
        other => panic!("unexpected HEAD resolve: {other:?}"),
    }
    assert!(matches!(reg.resolve_asset("POST", "/app/main.js"), mare_host::AssetResolve::MethodNotAllowed));
    assert!(matches!(reg.resolve_asset("GET", "/app/%2e%2e/secret.txt"), mare_host::AssetResolve::BadRequest(_)));
    #[cfg(unix)]
    assert!(matches!(reg.resolve_asset("GET", "/app/escape.txt"), mare_host::AssetResolve::NotFound));
    match reg.resolve_asset("GET", "/app/dashboard") {
        mare_host::AssetResolve::File { content_type, bytes, .. } => {
            assert_eq!(content_type, "text/html; charset=utf-8");
            assert_eq!(&bytes[..], b"<h1>app</h1>");
        }
        other => panic!("SPA fallback failed: {other:?}"),
    }
    match reg.resolve_asset("GET", "/app/v1.0/dashboard") {
        mare_host::AssetResolve::File { content_type, bytes, .. } => {
            assert_eq!(content_type, "text/html; charset=utf-8");
            assert_eq!(&bytes[..], b"<h1>app</h1>");
        }
        other => panic!("SPA fallback with dotted parent segment failed: {other:?}"),
    }
    assert!(matches!(reg.resolve_asset("GET", "/app/v1.0/missing.js"), mare_host::AssetResolve::NotFound));
    assert!(reg.unregister_asset(&asset_id));
}

#[derive(Debug, PartialEq, Eq)]
enum WsCloseOutcome {
    Closed(Option<u16>),
    Error(String),
    Eof,
}

async fn read_ws_close<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>, reply_ping: bool) -> WsCloseOutcome
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        match ws.next().await {
            Some(Ok(Message::Ping(p))) if reply_ping => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Some(Ok(Message::Close(cf))) => return WsCloseOutcome::Closed(cf.map(|c| u16::from(c.code))),
            Some(Err(e)) => return WsCloseOutcome::Error(e.to_string()),
            None => return WsCloseOutcome::Eof,
            _ => {}
        }
    }
}

#[test]
fn ws_overload_drain_wait_covers_inflight_send_and_close_flush() {
    let required = crate::web::WS_SEND_TIMEOUT + crate::web::OVERLOAD_CLOSE_TIMEOUT + crate::web::WS_SHUTDOWN_TIMEOUT;
    assert!(
        WRITER_OVERLOAD_DRAIN_WAIT >= required,
        "WRITER_OVERLOAD_DRAIN_WAIT ({WRITER_OVERLOAD_DRAIN_WAIT:?}) must cover WS_SEND_TIMEOUT + OVERLOAD_CLOSE_TIMEOUT + WS_SHUTDOWN_TIMEOUT ({required:?}) so serve_with_io does not abort ws_pump before Close(1013) flushes"
    );
}

#[tokio::test]
async fn ws_close_4001_on_token_rotation_and_1013_on_overload() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home_guard = crate::rpc::rpc_harness::EnvGuard::set("MARE_HOME", home.path());
            let tok_path = mare_shared::paths::host_token_file();
            let initial_tok = rotate_host_token_at(&tok_path).unwrap();

            let work = tempfile::tempdir().unwrap();
            let opts = HostOptions {
                cwd: work.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(sid.clone()), false);

            let cfg = rt.host.config();
            let mut srv = crate::web::start_host_webserver_with_overrides(
                &rpc,
                &cfg,
                None,
                crate::web::WebTransportOverrides {
                    ws_ping_interval: Some(Duration::from_millis(50)),
                    ws_pong_timeout: Some(Duration::from_millis(5000)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let addr = srv.addr;

            // 1. Token rotation on RuntimeFile closes active WS client with 4001.
            let ws_url1 = format!("ws://{addr}/rpc?token={initial_tok}");
            let (mut ws1, _) = tokio_tungstenite::connect_async(ws_url1).await.unwrap();
            ws1.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = ws_next_text_matching(&mut ws1, "").await;
            let rotated_tok = rotate_host_token_at(&tok_path).unwrap();
            assert_ne!(rotated_tok, initial_tok);
            let close_code_4001 = tokio::time::timeout(Duration::from_secs(3), read_ws_close(&mut ws1, true))
                .await
                .expect("ws1 close after token rotation timed out");
            assert_eq!(close_code_4001, WsCloseOutcome::Closed(Some(4001)), "token rotation must close live WS with 4001");

            // 2. Slow-consumer output overflow closes WS client with 1013 (TryAgainLater).
            let ws_url2 = format!("ws://{addr}/rpc?token={rotated_tok}");
            let (mut ws2, _) = tokio_tungstenite::connect_async(ws_url2).await.unwrap();
            ws2.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = ws_next_text_matching(&mut ws2, "").await;
            ws2.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 2, "method": "events.subscribe", "params": { "scope": "all", "include": ["custom/flood"] } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = ws_next_text_matching(&mut ws2, "\"id\":2").await;

            // Emit one real subscribed event, then saturate OUT_BYTES (64 MiB) directly on the live
            // WS connection's outbound queue without reading ws2 so TCP backpressures ws_pump and
            // out_budget overflows -> 1013 well within WS_SEND_TIMEOUT (5s) even on loaded CI runners.
            rt.host.emit_json("custom/flood", json!({ "probe": true })).await;
            tokio::task::yield_now().await;
            let ws2_conn = rpc
                .connections
                .borrow()
                .values()
                .filter_map(|w| w.upgrade())
                .find(|c| !c.overflowed.get())
                .expect("live ws2 connection");
            let pad = "x".repeat(896 * 1024);
            let flood_params = json!({ "event": "custom/flood", "data": { "pad": pad } }).to_string();
            for _ in 0..128 {
                if ws2_conn.overflowed.get() {
                    break;
                }
                ws2_conn.send_raw_event(&flood_params);
            }
            assert!(ws2_conn.overflowed.get(), "ws2 connection must overflow out_budget during flood");
            drop(ws2_conn);
            let close_code_1013 = tokio::time::timeout(Duration::from_secs(10), read_ws_close(&mut ws2, false))
                .await
                .expect("ws2 close after overload timed out");
            assert_eq!(
                close_code_1013,
                WsCloseOutcome::Closed(Some(1013)),
                "overloaded WS consumer must close with 1013"
            );

            // 3. Binary WebSocket frame is refused with close code 1003 (Unsupported).
            let ws_url3 = format!("ws://{addr}/rpc?token={rotated_tok}");
            let (mut ws3, _) = tokio_tungstenite::connect_async(ws_url3).await.unwrap();
            ws3.send(Message::Binary(vec![1, 2, 3].into())).await.unwrap();
            let close_code_1003 = tokio::time::timeout(Duration::from_secs(3), read_ws_close(&mut ws3, false))
                .await
                .expect("ws3 binary close timed out");
            assert_eq!(close_code_1003, WsCloseOutcome::Closed(Some(1003)), "binary WS frame must close with 1003");

            srv.shutdown().await;
            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn token_rotation_rejects_inbound_rpc_immediately_under_default_ping_interval() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home_guard = crate::rpc::rpc_harness::EnvGuard::set("MARE_HOME", home.path());
            let tok_path = mare_shared::paths::host_token_file();
            let initial_tok = rotate_host_token_at(&tok_path).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();

            let ws_url = format!("ws://{}/rpc?token={initial_tok}", srv.addr);
            let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.unwrap();
            ws.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = ws_next_text_matching(&mut ws, "").await;

            // Rotate token under default 15s ping interval, then immediately send inbound RPC.
            let _rotated = rotate_host_token_at(&tok_path).unwrap();
            ws.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 2, "method": "webserver.get", "params": {} })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            let outcome = tokio::time::timeout(Duration::from_millis(800), async {
                loop {
                    match ws.next().await {
                        Some(Ok(Message::Text(t))) => panic!("revoked token must not execute inbound RPC: {t}"),
                        Some(Ok(Message::Close(cf))) => break cf.map(|c| u16::from(c.code)),
                        Some(Err(e)) => panic!("unexpected ws err after rotation: {e}"),
                        None => panic!("expected Close(4001), got EOF"),
                        _ => {}
                    }
                }
            })
            .await
            .expect("inbound RPC on rotated token must immediately trigger Close(4001) without waiting 15s ping");
            assert_eq!(outcome, Some(4001));

            srv.shutdown().await;
            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn webserver_plugin_reload_reclaims_routes_and_assets_via_lib_owned() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let plugins_dir = dir.path().join(".mare/plugins");
            let assets_dir = dir.path().join("plug-ui");
            std::fs::create_dir_all(&plugins_dir).unwrap();
            std::fs::create_dir_all(&assets_dir).unwrap();
            std::fs::write(assets_dir.join("index.html"), "<h1>plugin-v1</h1>").unwrap();
            let plugin_file = plugins_dir.join("testweb.lua");
            std::fs::write(
                &plugin_file,
                r#"return {
    name = "testweb",
    inject = { "webserver" },
    apply = function(ctx)
        ctx.webserver:register_route("/plug-route", {
            method = "GET",
            handle = function()
                return { status = 200, body = "plug-v1" }
            end,
        })
        ctx.webserver:register_assets("plug-ui", { prefix = "/plug-ui" })
    end,
}"#,
            )
            .unwrap();

            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": "test-plug-token-0123456789abcdef",
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();

            let routes = rpc.manager.web().list_routes();
            assert_eq!(routes.len(), 1, "expected 1 plugin route: {routes:?}");
            assert_eq!(routes[0]["plugin"], "testweb", "plugin attribution missing: {routes:?}");
            let assets = rpc.manager.web().list_assets();
            assert!(assets.iter().any(|a| a["prefix"] == "/plug-ui" && a["plugin"] == "testweb"), "{assets:?}");

            // Reload plugin -> old route/asset reclaimed so re-registration does not conflict!
            std::fs::write(
                &plugin_file,
                r#"return {
    name = "testweb",
    inject = { "webserver" },
    apply = function(ctx)
        ctx.webserver:register_route("/plug-route", {
            method = "GET",
            handle = function()
                return { status = 200, body = "plug-v2" }
            end,
        })
        ctx.webserver:register_assets("plug-ui", { prefix = "/plug-ui" })
    end,
}"#,
            )
            .unwrap();
            rt.host.kernel.reload(Some("testweb")).await.unwrap();
            let r2 = raw_http(
                srv.addr,
                &format!(
                    "GET /plug-route HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer test-plug-token-0123456789abcdef\r\nConnection: close\r\n\r\n",
                    srv.addr
                ),
            )
            .await;
            assert!(r2.starts_with("HTTP/1.1 200") && r2.contains("plug-v2"), "reload must replace route cleanly: {r2}");

            // Disable/reload empty -> route and assets reclaimed (404)
            std::fs::write(&plugin_file, "return { name = \"testweb\", apply = function() end }\n").unwrap();
            rt.host.kernel.reload(Some("testweb")).await.unwrap();
            assert!(rpc.manager.web().list_routes().is_empty(), "routes leaked after reload");
            let a_after = rpc.manager.web().list_assets();
            assert!(!a_after.iter().any(|a| a["prefix"] == "/plug-ui"), "assets leaked after reload: {a_after:?}");

            srv.shutdown().await;
            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn declarative_web_assets_refcounted_across_multi_session_hosts() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let plugins_dir = dir.path().join(".mare/plugins/declweb");
            let ui_dir = plugins_dir.join("dist");
            std::fs::create_dir_all(&ui_dir).unwrap();
            std::fs::write(ui_dir.join("index.html"), "<h1>shared-spa</h1>").unwrap();
            std::fs::write(
                plugins_dir.join("init.lua"),
                r#"return {
    name = "declweb",
    web = { dir = "dist", fallback = "index.html" },
    apply = function() end,
}"#,
            )
            .unwrap();

            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let sid1 = rt1.session_id.clone();
            let rt2 = manager.create_session(opts.clone()).await.unwrap();
            let sid2 = rt2.session_id.clone();

            let problems2 = rt2.host.kernel.problems();
            assert!(
                !problems2.iter().any(|p| p.contains("asset_conflict")),
                "second session must not hit asset_conflict: {problems2:?}"
            );
            let assets = manager.web().list_assets();
            assert_eq!(
                assets.iter().filter(|a| a["prefix"] == "/plugins/declweb").count(),
                1,
                "shared declarative mount should be deduplicated: {assets:?}"
            );

            // Closing session 1 must keep the mount alive while session 2 is open.
            manager.close_session(&sid1).await.unwrap();
            match manager.web().resolve_asset("GET", "/plugins/declweb/index.html") {
                mare_host::AssetResolve::File { bytes, .. } => {
                    assert_eq!(String::from_utf8_lossy(&bytes), "<h1>shared-spa</h1>");
                }
                other => panic!("expected File while session 2 still owns mount, got {other:?}"),
            }

            // Closing session 2 (last owner) removes the mount.
            manager.close_session(&sid2).await.unwrap();
            assert!(
                matches!(
                    manager.web().resolve_asset("GET", "/plugins/declweb/index.html"),
                    mare_host::AssetResolve::NotMatched
                ),
                "mount must be removed after last owning session closes"
            );

            let _ = manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn ws_slow_send_shutdown_and_max_connections_and_oversized_1009() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": "test-conn-token-0123456789abcdef",
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = crate::web::start_host_webserver_with_overrides(
                &rpc,
                &cfg,
                None,
                crate::web::WebTransportOverrides {
                    max_connections: Some(1),
                    ws_max_message_bytes: Some(1024),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let addr = srv.addr;

            // 1. Open WS 1 occupies the single max_connections = 1 permit even after 101 upgrade.
            let ws_url = format!("ws://{addr}/rpc?token=test-conn-token-0123456789abcdef");
            let (mut ws1, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
            ws1.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = ws_next_text_matching(&mut ws1, "").await;

            // 2nd HTTP /readyz must stall while ws1 holds the permit.
            let addr_probe = addr;
            let probe = tokio::task::spawn_local(async move {
                raw_http(addr_probe, &format!("GET /readyz HTTP/1.1\r\nHost: {addr_probe}\r\nConnection: close\r\n\r\n")).await
            });
            tokio::time::sleep(Duration::from_millis(80)).await; // sleep-ok: verify max_connections=1 blocks 2nd connection while WS1 is open
            assert!(!probe.is_finished(), "open WS must hold max_connections permit until closed");

            // 2. Sending oversized WS frame > 1024 bytes triggers Close(1009) and releases permit.
            let big = "a".repeat(2048);
            let _ = ws1.send(Message::Text(big.into())).await;
            let close_1009 = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match ws1.next().await {
                        Some(Ok(Message::Close(cf))) => break cf.map(|c| u16::from(c.code)),
                        Some(Err(_)) | None => break None,
                        _ => {}
                    }
                }
            })
            .await
            .expect("oversized frame close timed out");
            assert_eq!(close_1009, Some(1009), "oversized WS frame must close with 1009 Size");
            drop(ws1);

            let ready2 = tokio::time::timeout(Duration::from_secs(3), probe)
                .await
                .expect("probe did not unblock after WS1 close")
                .unwrap();
            assert!(ready2.starts_with("HTTP/1.1 200"), "{ready2}");

            // 3. Stalled outbound sink.send + server shutdown terminates promptly without hanging.
            let (mut ws_stall, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
            ws_stall.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = ws_next_text_matching(&mut ws_stall, "").await;
            ws_stall.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 2, "method": "events.subscribe", "params": { "scope": "all", "include": ["custom/flood"] } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = ws_next_text_matching(&mut ws_stall, "\"id\":2").await;

            // Flood without reading from ws_stall so sink.send blocks on TCP buffer, then shut down!
            let flood_payload = json!({ "pad": "y".repeat(256 * 1024) });
            for _ in 0..40 {
                rt.host.emit_json("custom/flood", flood_payload.clone()).await;
            }
            tokio::time::timeout(Duration::from_secs(3), srv.shutdown())
                .await
                .expect("srv.shutdown must not hang on stalled WS sink.send");
            tokio::time::timeout(Duration::from_secs(2), async {
                while !rpc.connections.borrow().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("stalled WS connection must exit and leave rpc.connections empty after srv.shutdown");
            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all())
                .await
                .expect("shutdown_all timed out");
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn tls_handshake_timeout_and_http_keepalive_shutdown() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let cert_path = dir.path().join("cert.pem");
            let key_path = dir.path().join("key.pem");
            std::fs::write(&cert_path, TEST_CERT_PEM).unwrap();
            std::fs::write(&key_path, TEST_KEY_PEM).unwrap();

            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": "test-tls-timeout-token-01234567",
                        "tls_cert": cert_path,
                        "tls_key": key_path,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = crate::web::start_host_webserver_with_overrides(
                &rpc,
                &cfg,
                None,
                crate::web::WebTransportOverrides {
                    max_connections: Some(1),
                    header_read_timeout: Some(Duration::from_millis(80)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

            // 1. Stalled TCP client sends no TLS ClientHello -> timed out after ~80ms, freeing max_connections=1 permit.
            let mut silent_tcp = TcpStream::connect(srv.addr).await.unwrap();
            let mut eof_buf = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_secs(2), silent_tcp.read(&mut eof_buf))
                .await
                .expect("stalled TLS handshake must time out cleanly")
                .unwrap();
            assert_eq!(n, 0, "stalled TLS socket should close cleanly");

            // 2. Keep-alive TLS HTTP connection remains open after 200; srv.shutdown() closes it cleanly.
            let client_cfg = ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAnyTestCert))
                .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(client_cfg));
            let tcp2 = TcpStream::connect(srv.addr).await.unwrap();
            let mut tls2 = connector.connect(ServerName::try_from("localhost").unwrap(), tcp2).await.unwrap();
            let req = format!(
                "GET /readyz HTTP/1.1\r\nHost: localhost:{}\r\nConnection: keep-alive\r\n\r\n",
                srv.addr.port()
            );
            tls2.write_all(req.as_bytes()).await.unwrap();
            let mut head = vec![0u8; 256];
            let read_n = tokio::time::timeout(Duration::from_secs(2), tls2.read(&mut head)).await.unwrap().unwrap();
            let head_str = String::from_utf8_lossy(&head[..read_n]);
            assert!(head_str.starts_with("HTTP/1.1 200"), "{head_str}");

            tokio::time::timeout(Duration::from_secs(3), srv.shutdown())
                .await
                .expect("srv.shutdown must interrupt idle keep-alive TLS/HTTP connections");
            let mut keepalive_eof = [0u8; 16];
            let eof_n = tokio::time::timeout(Duration::from_secs(2), tls2.read(&mut keepalive_eof))
                .await
                .expect("idle keep-alive TLS/HTTP connection must close within 2s after srv.shutdown")
                .unwrap();
            assert_eq!(eof_n, 0, "expected clean EOF on idle keep-alive TLS socket after shutdown");
            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all())
                .await
                .expect("shutdown_all timed out");
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn plaintext_listener_behind_https_reverse_proxy_allows_same_authority_origin() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": "test-proxy-token-0123456789abcdef",
                        "trusted_hosts": ["mare.example.test"],
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            assert!(!srv.tls);

            // Stage A HTTPS reverse proxy / Tailscale Serve forwarding to plaintext loopback listener:
            // Host: mare.example.test + Origin: https://mare.example.test must succeed (200), not 403!
            let proxy_ready = raw_http(
                srv.addr,
                "GET /readyz HTTP/1.1\r\nHost: mare.example.test\r\nOrigin: https://mare.example.test\r\nConnection: close\r\n\r\n",
            )
            .await;
            assert!(proxy_ready.starts_with("HTTP/1.1 200"), "HTTPS reverse proxy Origin must be accepted: {proxy_ready}");

            // Same-authority WS upgrade behind HTTPS reverse proxy must succeed too.
            let mut ws_req = format!("ws://{}/rpc?token=test-proxy-token-0123456789abcdef", srv.addr)
                .into_client_request()
                .unwrap();
            ws_req.headers_mut().insert("host", http::HeaderValue::from_static("mare.example.test"));
            ws_req.headers_mut().insert("origin", http::HeaderValue::from_static("https://mare.example.test"));
            let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.expect("HTTPS proxy WS upgrade must succeed");
            ws.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let init_txt = ws_next_text_matching(&mut ws, "").await;
            assert!(init_txt.contains("\"id\":1"), "{init_txt}");
            drop(ws);

            // Cross-authority Origin must still be rejected 403.
            let cross_origin = raw_http(
                srv.addr,
                "GET /readyz HTTP/1.1\r\nHost: mare.example.test\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n",
            )
            .await;
            assert!(cross_origin.starts_with("HTTP/1.1 403"), "cross-authority Origin must remain 403: {cross_origin}");

            tokio::time::timeout(Duration::from_secs(3), srv.shutdown()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all()).await.unwrap();
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn head_asset_validates_without_reading_body_and_get_serves_off_localset() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let site = dir.path().join("site");
            std::fs::create_dir_all(&site).unwrap();
            let large_payload = vec![b'x'; 512 * 1024];
            std::fs::write(site.join("large.bin"), &large_payload).unwrap();
            // Sparse 33 MiB file exceeding MAX_STATIC_FILE_BYTES (32 MiB): HEAD must reject 413 without reading.
            let oversized = std::fs::File::create(site.join("oversized.bin")).unwrap();
            oversized.set_len(33 * 1024 * 1024).unwrap();

            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": "test-head-token-0123456789abcdef",
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = Rc::new(std::cell::RefCell::new(Some(rt.session_id.clone())));
            manager
                .web()
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/assets",
                    dir: &site,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: rt.host.instance_id,
                    owner_session_id: sid,
                    plugin: None,
                    declarative: false,
                })
                .unwrap();

            match manager.web().resolve_asset("HEAD", "/assets/large.bin") {
                mare_host::AssetResolve::File { content_type, content_length, bytes, head_only, .. } => {
                    assert_eq!(content_type, "application/octet-stream");
                    assert_eq!(content_length, large_payload.len() as u64);
                    assert!(head_only);
                    assert!(bytes.is_empty(), "HEAD must not read body bytes into memory");
                }
                other => panic!("unexpected HEAD resolve: {other:?}"),
            }
            assert!(matches!(
                manager.web().resolve_asset("HEAD", "/assets/oversized.bin"),
                mare_host::AssetResolve::TooLarge
            ));

            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let token = "test-head-token-0123456789abcdef";

            let head_res = raw_http(
                srv.addr,
                &format!(
                    "HEAD /assets/large.bin HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
                    srv.addr
                ),
            )
            .await;
            assert!(head_res.starts_with("HTTP/1.1 200"), "{head_res}");
            assert!(head_res.ends_with("\r\n\r\n"), "HEAD must return empty body: {head_res:?}");

            let oversized_res = raw_http(
                srv.addr,
                &format!(
                    "HEAD /assets/oversized.bin HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
                    srv.addr
                ),
            )
            .await;
            assert!(oversized_res.starts_with("HTTP/1.1 413"), "{oversized_res}");

            let get_res = raw_http(
                srv.addr,
                &format!(
                    "GET /assets/large.bin HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
                    srv.addr
                ),
            )
            .await;
            assert!(get_res.starts_with("HTTP/1.1 200"), "{get_res}");
            let (_, body) = get_res.split_once("\r\n\r\n").unwrap();
            assert_eq!(body.len(), large_payload.len());

            tokio::time::timeout(Duration::from_secs(3), srv.shutdown()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all()).await.unwrap();
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn queued_asset_lookup_returns_404_when_mount_is_unregistered_or_reregistered_mid_read() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let site_a = dir.path().join("site_a");
            let site_b = dir.path().join("site_b");
            std::fs::create_dir_all(&site_a).unwrap();
            std::fs::create_dir_all(&site_b).unwrap();
            std::fs::write(site_a.join("data.txt"), b"from-mount-a").unwrap();
            std::fs::write(site_b.join("data.txt"), b"from-mount-b").unwrap();

            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": "test-race-token-0123456789abcdef",
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = Rc::new(std::cell::RefCell::new(Some(rt.session_id.clone())));
            let id_a = manager
                .web()
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/app",
                    dir: &site_a,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: rt.host.instance_id,
                    owner_session_id: sid.clone(),
                    plugin: None,
                    declarative: false,
                })
                .unwrap();

            let rpc = RpcRuntime::new(manager.clone(), opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let token = "test-race-token-0123456789abcdef";

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            crate::web::before_next_asset_read(move || {
                let _ = entered_tx.send(());
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });

            let addr = srv.addr;
            let raw_req = format!(
                "GET /app/data.txt HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            );
            let req_fut = tokio::task::spawn_local(async move { raw_http(addr, &raw_req).await });

            // Wait until the blocking read task has entered, then unregister mount A and replace /app with mount B.
            tokio::time::timeout(Duration::from_secs(3), entered_rx).await.unwrap().unwrap();
            assert!(manager.web().unregister_asset(&id_a));
            manager
                .web()
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/app",
                    dir: &site_b,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: rt.host.instance_id,
                    owner_session_id: sid,
                    plugin: None,
                    declarative: false,
                })
                .unwrap();
            release_tx.send(()).unwrap();

            let raced_res = tokio::time::timeout(Duration::from_secs(3), req_fut).await.unwrap().unwrap();
            assert!(
                raced_res.starts_with("HTTP/1.1 404"),
                "stale queued lookup after mount replacement must return 404, got: {raced_res}"
            );

            // A fresh request sees the newly registered mount B.
            let fresh_res = raw_http(
                addr,
                &format!(
                    "GET /app/data.txt HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(fresh_res.starts_with("HTTP/1.1 200"), "{fresh_res}");
            assert!(fresh_res.ends_with("from-mount-b"), "{fresh_res}");

            tokio::time::timeout(Duration::from_secs(3), srv.shutdown()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all()).await.unwrap();
            drop(guard);
        })
        .await;
}

/// Receiving a malformed WebSocket frame (protocol error, e.g. unmasked client frame per RFC 6455)
/// must elicit a best-effort WebSocket Close(1002 Protocol Error) frame before closing.
#[tokio::test]
async fn ws_protocol_error_closes_with_1002() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let token = "test-ws1002-token-0123456789abcdef";
            let (_dir, _guard, rpc, _cr, _cw, task, _sid) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": token,
                    "accept_partial": ["fs_host_protect"]
                }
            }))
            .await;

            let cfg = rpc.anchor_host().unwrap().config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;

            // Perform raw HTTP/1.1 WebSocket upgrade so we can inject a raw unmasked client frame.
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let upgrade = format!(
                "GET /rpc HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\
                 Authorization: Bearer {token}\r\n\r\n"
            );
            stream.write_all(upgrade.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();

            // Read HTTP 101 response headers.
            let mut hdr = Vec::new();
            let mut tmp = [0u8; 1];
            tokio::time::timeout(Duration::from_secs(3), async {
                while !hdr.ends_with(b"\r\n\r\n") {
                    let n = stream.read(&mut tmp).await.unwrap();
                    assert!(n > 0, "EOF during WS handshake");
                    hdr.push(tmp[0]);
                }
            })
            .await
            .expect("WS handshake timeout");
            let hdr_str = String::from_utf8_lossy(&hdr);
            assert!(hdr_str.starts_with("HTTP/1.1 101"), "expected 101 upgrade, got: {hdr_str}");

            // Send an unmasked client text frame (FIN=1, opcode=1, MASK=0, len=2, "hi") -> RFC 6455 protocol error.
            stream.write_all(&[0x81, 0x02, b'h', b'i']).await.unwrap();
            stream.flush().await.unwrap();

            // Read server's close frame and verify status code 1002.
            let mut raw = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut raw)).await;
            let close_code = if raw.len() >= 4 && (raw[0] & 0x0f) == 0x08 && (raw[1] & 0x7f) >= 2 {
                Some(u16::from_be_bytes([raw[2], raw[3]]))
            } else {
                None
            };
            assert_eq!(
                close_code,
                Some(1002),
                "WebSocket protocol error must close with 1002 (Protocol Error), raw server bytes: {raw:?}"
            );

            srv.shutdown().await;
            task.abort();
            let _ = task.await;
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// Without an explicit `ws_max_frame_bytes` override, the WebSocket single-frame size limit must
/// default to the message size limit (`MAX_LINE` = 64 MiB), accepting a 17 MiB single frame.
#[tokio::test]
async fn ws_frame_limit_defaults_to_message_limit() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let token = "test-wsframe-token-0123456789abcdef";
            let (_dir, _guard, rpc, _cr, _cw, task, _sid) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": token,
                    "accept_partial": ["fs_host_protect"]
                }
            }))
            .await;

            let cfg = rpc.anchor_host().unwrap().config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;

            let ws_url = format!("ws://{addr}/rpc?token={token}");
            let mut client_cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
            client_cfg.max_message_size = Some(crate::rpc::serve::MAX_LINE);
            client_cfg.max_frame_size = Some(crate::rpc::serve::MAX_LINE);
            let (mut ws, _) =
                tokio_tungstenite::connect_async_with_config(&ws_url, Some(client_cfg), false).await.unwrap();

            ws.send(Message::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let init_txt = ws_next_text_matching(&mut ws, "").await;
            let init_val: J = serde_json::from_str(&init_txt).unwrap();
            assert!(init_val["error"].is_null(), "{init_val}");

            // Send a single 17 MiB JSON-RPC text frame (> old 16 MiB frame cap, < 64 MiB message limit).
            let pad = 17 * 1024 * 1024;
            let mut big_req = String::with_capacity(pad + 96);
            big_req.push_str(r#"{"jsonrpc":"2.0","id":2,"method":"peer.info","params":{}"#);
            big_req.extend(std::iter::repeat_n(' ', pad));
            big_req.push('}');
            let send_res = ws.send(Message::Text(big_req.into())).await;

            let reply = if let Err(send_err) = send_res {
                Err(format!("sending 17 MiB single frame failed (server closed early): {send_err}"))
            } else {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        match ws.next().await {
                            Some(Ok(Message::Text(t))) => {
                                let v: J = serde_json::from_str(&t).unwrap();
                                if v["id"] == 2 {
                                    break Ok(v);
                                }
                            }
                            Some(Ok(Message::Ping(p))) => {
                                ws.send(Message::Pong(p)).await.unwrap();
                            }
                            Some(Ok(Message::Close(cf))) => {
                                break Err(format!(
                                    "server closed connection instead of accepting 17 MiB frame: {cf:?}"
                                ));
                            }
                            other => break Err(format!("unexpected ws outcome on 17 MiB frame: {other:?}")),
                        }
                    }
                })
                .await
                .expect("timed out waiting for 17 MiB frame reply")
            };

            let val =
                reply.expect("default ws_max_frame_bytes must follow message limit and accept 17 MiB single frame");
            assert!(val["error"].is_null(), "17 MiB peer.info reply must succeed: {val}");

            let _ = ws.close(None).await;
            srv.shutdown().await;
            task.abort();
            let _ = task.await;
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// Plain HTTP is allowed when binding one explicit concrete address (including a concrete LAN IP)
/// Non-loopback binds (including wildcards like `0.0.0.0`, `[::]`, `*` and hostnames) are
/// allowed behind the single rule that non-loopback binds require TLS or `plain_http = true`.
#[tokio::test]
async fn non_loopback_wildcard_and_hostname_binds_require_tls_or_plain_http() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let token = "test-plainhttp-token-0123456789abcdef";
            let (dir, _guard, rpc, _cr, _cw, task, _sid) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
            }))
            .await;

            let cert_path = dir.path().join("cert.pem");
            let key_path = dir.path().join("key.pem");
            std::fs::write(&cert_path, TEST_CERT_PEM).unwrap();
            std::fs::write(&key_path, TEST_KEY_PEM).unwrap();

            // 1. Empty host is always rejected.
            let err_empty = start_host_webserver(
                &rpc,
                &json!({ "webserver": { "enabled": true, "host": "", "port": 0, "token": token, "plain_http": true } }),
                None,
            )
            .await
            .err()
            .expect("empty host must be refused");
            assert!(err_empty.contains("empty"), "{err_empty}");

            // 2. Non-loopback concrete/wildcard/hostname binds WITHOUT plain_http or TLS are refused.
            for non_loopback in ["192.0.2.10", "0.0.0.0", "[::]", "*", "mybox.invalid"] {
                let err_no_plain = start_host_webserver(
                    &rpc,
                    &json!({
                        "webserver": {
                            "enabled": true,
                            "host": non_loopback,
                            "port": 0,
                            "token": token,
                            "plain_http": false,
                            "accept_partial": ["fs_host_protect"]
                        }
                    }),
                    None,
                )
                .await
                .err()
                .unwrap_or_else(|| panic!("non-loopback `{non_loopback}` without TLS/plain_http must be refused"));
                assert!(
                    err_no_plain.contains("plain_http"),
                    "expected plain_http guidance for `{non_loopback}`: {err_no_plain}"
                );
            }

            // 3. Wildcard binds (`0.0.0.0`, `*`) with `plain_http = true` and with TLS succeed and expose usable loopback URLs.
            for wildcard in ["0.0.0.0", "*"] {
                let mut srv_plain = start_host_webserver(
                    &rpc,
                    &json!({
                        "webserver": {
                            "enabled": true,
                            "host": wildcard,
                            "port": 0,
                            "token": token,
                            "plain_http": true,
                            "accept_partial": ["fs_host_protect"]
                        }
                    }),
                    None,
                )
                .await
                .unwrap_or_else(|e| panic!("wildcard `{wildcard}` with plain_http=true must succeed: {e}"));
                assert!(srv_plain.addr.ip().is_unspecified());
                assert!(!srv_plain.tls);
                let info = rpc.manager.web().listener();
                assert_eq!(info.url.as_deref(), Some(format!("http://127.0.0.1:{}", srv_plain.addr.port()).as_str()));
                assert_eq!(
                    info.ws_url.as_deref(),
                    Some(format!("ws://127.0.0.1:{}/rpc", srv_plain.addr.port()).as_str())
                );
                srv_plain.shutdown().await;

                let mut srv_tls = start_host_webserver(
                    &rpc,
                    &json!({
                        "webserver": {
                            "enabled": true,
                            "host": wildcard,
                            "port": 0,
                            "token": token,
                            "tls_cert": cert_path,
                            "tls_key": key_path,
                            "accept_partial": ["fs_host_protect"]
                        }
                    }),
                    None,
                )
                .await
                .unwrap_or_else(|e| panic!("wildcard `{wildcard}` with TLS must succeed: {e}"));
                assert!(srv_tls.addr.ip().is_unspecified());
                assert!(srv_tls.tls);
                let info_tls = rpc.manager.web().listener();
                assert_eq!(
                    info_tls.url.as_deref(),
                    Some(format!("https://127.0.0.1:{}", srv_tls.addr.port()).as_str())
                );
                srv_tls.shutdown().await;

                // Wildcard TLS with trusted_hosts prefers the first configured trusted host in advertised URLs.
                let mut srv_tls_trusted = start_host_webserver(
                    &rpc,
                    &json!({
                        "webserver": {
                            "enabled": true,
                            "host": wildcard,
                            "port": 0,
                            "token": token,
                            "tls_cert": cert_path,
                            "tls_key": key_path,
                            "trusted_hosts": ["api.mare.test"],
                            "accept_partial": ["fs_host_protect"]
                        }
                    }),
                    None,
                )
                .await
                .unwrap_or_else(|e| panic!("wildcard `{wildcard}` with TLS+trusted_hosts must succeed: {e}"));
                let info_trusted = rpc.manager.web().listener();
                assert_eq!(
                    info_trusted.url.as_deref(),
                    Some(format!("https://api.mare.test:{}", srv_tls_trusted.addr.port()).as_str())
                );
                assert_eq!(
                    info_trusted.ws_url.as_deref(),
                    Some(format!("wss://api.mare.test:{}/rpc", srv_tls_trusted.addr.port()).as_str())
                );
                assert_eq!(info_trusted.host.as_deref(), Some("api.mare.test"));
                srv_tls_trusted.shutdown().await;
            }

            // 4. Concrete non-loopback address WITH plain_http = true passes policy (binds if assigned, else reaches TcpListener::bind).
            let local_lan_ip = std::net::UdpSocket::bind("0.0.0.0:0")
                .and_then(|s| {
                    s.connect("192.0.2.1:80")?;
                    s.local_addr()
                })
                .ok()
                .map(|a| a.ip())
                .filter(|ip| !ip.is_loopback() && !ip.is_unspecified());

            if let Some(lan_ip) = local_lan_ip {
                let mut srv = start_host_webserver(
                    &rpc,
                    &json!({
                        "webserver": {
                            "enabled": true,
                            "host": lan_ip.to_string(),
                            "port": 0,
                            "token": token,
                            "plain_http": true,
                            "accept_partial": ["fs_host_protect"]
                        }
                    }),
                    None,
                )
                .await
                .unwrap_or_else(|e| panic!("plain_http=true on concrete LAN IP {lan_ip} must succeed: {e}"));
                assert_eq!(srv.addr.ip(), lan_ip);
                assert!(!srv.tls);
                srv.shutdown().await;
            } else {
                let err_bind = start_host_webserver(
                    &rpc,
                    &json!({
                        "webserver": {
                            "enabled": true,
                            "host": "192.0.2.10",
                            "port": 0,
                            "token": token,
                            "plain_http": true,
                            "accept_partial": ["fs_host_protect"]
                        }
                    }),
                    None,
                )
                .await
                .err()
                .expect("unassigned TEST-NET IP should fail at OS bind, not policy");
                assert!(
                    err_bind.starts_with("cannot listen on 192.0.2.10:0"),
                    "plain_http=true on concrete non-loopback IP must pass policy to bind: {err_bind}"
                );
            }

            // 5. Non-loopback hostname WITH plain_http = true passes policy to TcpListener::bind (no IP-literal restriction).
            let err_hostname_bind = start_host_webserver(
                &rpc,
                &json!({
                    "webserver": {
                        "enabled": true,
                        "host": "mybox.invalid",
                        "port": 0,
                        "token": token,
                        "plain_http": true,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                None,
            )
            .await
            .err()
            .expect("unresolvable hostname should fail at bind/lookup, not policy");
            assert!(
                err_hostname_bind.starts_with("cannot listen on mybox.invalid:0"),
                "hostname with plain_http=true must pass policy to bind: {err_hostname_bind}"
            );

            // 6. `localhost` without TLS or plain_http still takes the loopback branch and starts cleanly.
            let mut srv_local = start_host_webserver(
                &rpc,
                &json!({
                    "webserver": {
                        "enabled": true,
                        "host": "localhost",
                        "port": 0,
                        "token": token,
                        "plain_http": false,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("localhost must remain allowed on loopback branch: {e}"));
            assert!(srv_local.addr.ip().is_loopback());
            srv_local.shutdown().await;

            task.abort();
            let _ = task.await;
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// Invalid UTF-8 in a WebSocket text frame closes with 1007 (Invalid), while an abrupt peer EOF
/// without a closing handshake (`ResetWithoutClosingHandshake`) is treated as clean EOF rather than
/// sending a 1002 protocol-error close frame.
#[tokio::test]
async fn ws_invalid_utf8_closes_with_1007_and_abrupt_reset_is_clean_eof() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let token = "test-ws1007-token-0123456789abcdef";
            let (_dir, _guard, rpc, _cr, _cw, task, _sid) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": token,
                    "accept_partial": ["fs_host_protect"]
                }
            }))
            .await;

            let cfg = rpc.anchor_host().unwrap().config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;

            async fn raw_ws_upgrade(addr: std::net::SocketAddr, token: &str) -> TcpStream {
                let mut stream = TcpStream::connect(addr).await.unwrap();
                let upgrade = format!(
                    "GET /rpc HTTP/1.1\r\n\
                     Host: {addr}\r\n\
                     Upgrade: websocket\r\n\
                     Connection: Upgrade\r\n\
                     Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                     Sec-WebSocket-Version: 13\r\n\
                     Authorization: Bearer {token}\r\n\r\n"
                );
                stream.write_all(upgrade.as_bytes()).await.unwrap();
                stream.flush().await.unwrap();
                let mut hdr = Vec::new();
                let mut tmp = [0u8; 1];
                tokio::time::timeout(Duration::from_secs(3), async {
                    while !hdr.ends_with(b"\r\n\r\n") {
                        let n = stream.read(&mut tmp).await.unwrap();
                        assert!(n > 0, "EOF during WS handshake");
                        hdr.push(tmp[0]);
                    }
                })
                .await
                .expect("WS handshake timeout");
                assert!(String::from_utf8_lossy(&hdr).starts_with("HTTP/1.1 101"));
                stream
            }

            // 1. Masked client text frame containing invalid UTF-8 (`0xff 0xfe`) -> Close(1007).
            let mut stream = raw_ws_upgrade(addr, token).await;
            stream.write_all(&[0x81, 0x82, 0x00, 0x00, 0x00, 0x00, 0xff, 0xfe]).await.unwrap();
            stream.flush().await.unwrap();

            let mut raw = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut raw)).await;
            let close_code = if raw.len() >= 4 && (raw[0] & 0x0f) == 0x08 && (raw[1] & 0x7f) >= 2 {
                Some(u16::from_be_bytes([raw[2], raw[3]]))
            } else {
                None
            };
            assert_eq!(
                close_code,
                Some(1007),
                "invalid UTF-8 text frame must close with 1007 (Invalid), raw server bytes: {raw:?}"
            );

            // 2. TCP half-close (FIN) without a WebSocket Close frame triggers
            //    `ResetWithoutClosingHandshake`; server must treat it as clean EOF and NOT send 1002.
            let mut reset_stream = raw_ws_upgrade(addr, token).await;
            reset_stream.shutdown().await.unwrap();
            let mut reset_raw = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(3), reset_stream.read_to_end(&mut reset_raw)).await;
            let reset_close_code =
                if reset_raw.len() >= 4 && (reset_raw[0] & 0x0f) == 0x08 && (reset_raw[1] & 0x7f) >= 2 {
                    Some(u16::from_be_bytes([reset_raw[2], reset_raw[3]]))
                } else {
                    None
                };
            assert_ne!(
                reset_close_code,
                Some(1002),
                "ResetWithoutClosingHandshake must be handled as EOF, not Close(1002): {reset_raw:?}"
            );

            srv.shutdown().await;
            task.abort();
            let _ = task.await;
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// Static-token webserver keeps `<state>/host/` absent while registering `<state>/web/` in
/// `host_protected()`, uses `0600` private permissions, never stores the token or `token_path`,
/// records `token_source`, and isolates concurrent listener instances per file.
#[tokio::test]
async fn static_token_webserver_protects_web_dir_and_isolates_concurrent_records() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home_guard = crate::rpc::rpc_harness::EnvGuard::set("MARE_HOME", home.path());
            let dir = tempfile::tempdir().unwrap();
            let token = "static-secret-token-0123456789abcdef";

            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);

            let cfg = json!({
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": token,
                    "accept_partial": ["fs_host_protect"]
                }
            });
            let mut srv1 = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let mut srv2 = start_host_webserver(&rpc, &cfg, None).await.unwrap();

            // 1. `<state>/host/` stays absent while `<state>/web/` is registered in `host_protected()`.
            let protected = mare_binding::ossandbox::protected::host_protected();
            let host_dir = mare_binding::ossandbox::protected::host_token_dir();
            let web_dir = mare_shared::paths::web_listeners_dir();
            assert!(protected.iter().any(|e| e.path == host_dir));
            assert!(protected.iter().any(|e| e.path == web_dir));
            for entry in &protected {
                let expected = if entry.path == web_dir {
                    mare_binding::ossandbox::protected::SecretStatus::Present
                } else {
                    mare_binding::ossandbox::protected::SecretStatus::Absent
                };
                assert_eq!(
                    mare_binding::ossandbox::protected::secret_status(entry),
                    expected,
                    "unexpected secret_status for {}",
                    entry.path.display()
                );
            }
            let lua = mlua::Lua::new();
            let policy = mare_binding::ossandbox::Policy::from_lua(
                &lua,
                &mlua::Value::String(lua.create_string("workspace-write").unwrap()),
                dir.path(),
            )
            .unwrap()
            .unwrap();
            assert!(
                policy
                    .missing(mare_binding::ossandbox::Backend::WinAcl)
                    .contains(&mare_binding::ossandbox::Cap::FsHostProtect),
                "active <state>/web listener record must cause WinAcl to require FsHostProtect"
            );
            assert!(
                policy
                    .missing(mare_binding::ossandbox::Backend::Landlock { partial: false })
                    .contains(&mare_binding::ossandbox::Cap::FsHostProtect),
                "active <state>/web listener record must cause Landlock to require FsHostProtect"
            );
            let mut seatbelt_custom = policy.clone();
            seatbelt_custom.profile = Some("(version 1)(allow default)".into());
            assert!(
                seatbelt_custom
                    .missing(mare_binding::ossandbox::Backend::Seatbelt)
                    .contains(&mare_binding::ossandbox::Cap::FsHostProtect),
                "active <state>/web listener record must cause custom Seatbelt profile to require FsHostProtect"
            );

            // 2. Both concurrent listeners write separate 0600 files under `<state>/web/`, without token or token_path.
            let web_dir = home.path().join("state").join("web");
            let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&web_dir)
                .expect("listener metadata must be written under <state>/web/")
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
                .collect();
            files.sort();
            assert_eq!(files.len(), 2, "two concurrent listeners must not overwrite each other: {files:?}");

            for f in &files {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode, 0o600, "listener metadata {} must be 0600, got {:o}", f.display(), mode);
                }
                #[cfg(windows)]
                {
                    assert_eq!(mare_shared::private::check(f), Ok(()), "listener metadata must have private DACL");
                }
                let raw = std::fs::read_to_string(f).unwrap();
                assert!(!raw.contains(token), "listener metadata must never contain raw token: {raw}");
                let parsed: J = serde_json::from_str(&raw).unwrap();
                assert_eq!(parsed["token_source"], "static", "record must declare token_source: {parsed}");
                assert!(parsed.get("token_path").is_none(), "record must not store token_path: {parsed}");
            }

            // 3. Shutting down srv1 removes only its own record; srv2's record stays until srv2 shuts down.
            srv1.shutdown().await;
            let remaining: Vec<std::path::PathBuf> = std::fs::read_dir(&web_dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
                .collect();
            assert_eq!(remaining.len(), 1, "shutting down srv1 must keep srv2 record alive: {remaining:?}");

            srv2.shutdown().await;
            let after_both: Vec<std::path::PathBuf> = std::fs::read_dir(&web_dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
                .collect();
            assert!(after_both.is_empty(), "shutting down srv2 must remove its record: {after_both:?}");

            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn idle_ws_connection_closes_immediately_on_token_rotation() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home = crate::rpc::rpc_harness::EnvGuard::set("MARE_HOME", home.path());
            let tok_path = mare_shared::paths::host_token_file();
            let initial_tok = rotate_host_token_at(&tok_path).unwrap();
            let dir = tempfile::tempdir().unwrap();

            let opts = HostOptions {
                cwd: dir.path().to_path_buf(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();

            let ws_url = format!("ws://{}/rpc?token={initial_tok}", srv.addr);
            let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.unwrap();
            ws.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = ws_next_text_matching(&mut ws, "").await;

            // Rotate token while connection is completely idle under 15s ping interval.
            let _rotated = rotate_host_token_at(&tok_path).unwrap();

            let outcome = tokio::time::timeout(Duration::from_millis(800), async {
                loop {
                    match ws.next().await {
                        Some(Ok(Message::Close(cf))) => break cf.map(|c| u16::from(c.code)),
                        Some(Err(e)) => panic!("unexpected ws err after idle rotation: {e}"),
                        None => panic!("expected Close(4001), got EOF"),
                        _ => {}
                    }
                }
            })
            .await
            .expect("idle WS connection must close immediately with 4001 on token rotation without waiting 15s ping");
            assert_eq!(outcome, Some(4001));

            srv.shutdown().await;
            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

fn build_manifest_for_dir(
    plugin: &str,
    dist_dir: &std::path::Path,
    source_commit: Option<&str>,
    release_tag: Option<&str>,
) -> String {
    use sha2::Digest as _;
    let mut entries = Vec::new();
    let mut raw_entries: Vec<(String, u64, [u8; 32])> = Vec::new();
    let mut stack = vec![(dist_dir.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let mut paths: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            let name = p.file_name().unwrap().to_str().unwrap().to_string();
            let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if p.is_dir() {
                stack.push((p, rel));
            } else {
                let bytes = std::fs::read(&p).unwrap();
                let raw: [u8; 32] = sha2::Sha256::digest(&bytes).into();
                let hex = hex::encode(raw);
                entries.push(json!({ "path": rel, "size": bytes.len(), "sha256": format!("sha256:{hex}") }));
                raw_entries.push((rel, bytes.len() as u64, raw));
            }
        }
    }
    let dist_digest =
        mare_host::web_assets::compute_dist_digest(raw_entries.iter().map(|(p, sz, h)| (p.as_str(), *sz, h)));
    let mut manifest = json!({
        "schema_version": 1,
        "plugin": plugin,
        "dist_digest": dist_digest,
        "files": entries,
    });
    if let Some(sc) = source_commit {
        manifest["source_commit"] = json!(sc);
    }
    if let Some(rt) = release_tag {
        manifest["release_tag"] = json!(rt);
    }
    serde_json::to_string_pretty(&manifest).unwrap()
}

fn split_http_head_body(raw: &str) -> (String, String) {
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
    (head.to_string(), body.to_string())
}

fn header_value(head: &str, name: &str) -> Option<String> {
    let needle = format!("{}:", name.to_ascii_lowercase());
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && format!("{}:", k.trim().to_ascii_lowercase()) == needle
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

async fn duplex_http_request(
    rpc: Rc<RpcRuntime>,
    token: &str,
    bind_addr: SocketAddr,
    peer_addr: SocketAddr,
    is_loopback_bind: bool,
    has_tls: bool,
    req: &str,
) -> String {
    let token = token.to_string();
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let srv_fut = tokio::task::spawn_local(async move {
        crate::web::serve_test_http_with_transport(
            server,
            rpc,
            &token,
            bind_addr,
            peer_addr,
            is_loopback_bind,
            has_tls,
        )
        .await;
    });
    client.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), client.read_to_end(&mut buf)).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), srv_fut).await;
    String::from_utf8_lossy(&buf).to_string()
}

#[tokio::test]
async fn declarative_panel_merge_conflict_and_untrusted_isolation() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home = crate::rpc::rpc_harness::EnvGuard::set("MARE_HOME", home.path());
            let dir = tempfile::tempdir().unwrap();

            // 1. Same active source + same asset root with identical normalized spec merges cleanly;
            //    conflicting spec emits webserver.panel_conflict and stops publishing that conflicting panel.
            let plugin_dir = dir.path().join(".mare/plugins/dual-decl");
            std::fs::create_dir_all(plugin_dir.join("dist/panels")).unwrap();
            std::fs::write(plugin_dir.join("dist/index.html"), "<html>ok</html>").unwrap();
            std::fs::write(plugin_dir.join("dist/panels/same.html"), "<html>same</html>").unwrap();
            std::fs::write(plugin_dir.join("dist/panels/clash.html"), "<html>clash</html>").unwrap();
            std::fs::write(
                plugin_dir.join("init.lua"),
                r#"
return {
  name = "dual-decl",
  web = {
    dir = "dist",
    panels = {
      {
        panel_id = "same",
        title = "Same Panel",
        slot = "sidebar",
        entry = "panels/same.html",
        requires_services = { { service = "usage", methods = { "list", "get" } } },
      },
      {
        panel_id = "clash",
        title = "Lua Title",
        slot = "main",
        entry = "panels/clash.html",
      },
    },
  },
  apply = function() end,
}
"#,
            )
            .unwrap();
            std::fs::write(
                plugin_dir.join("mare-plugin.toml"),
                r#"
name = "dual-decl"
[web]
dir = "dist"

[[web.panels]]
panel_id = "same"
title = "Same Panel"
slot = "sidebar"
entry = "panels/same.html"
scope = "session"
requires_services = [{ service = "usage", methods = ["get", "list"] }]
order = 0

[[web.panels]]
panel_id = "clash"
title = "TOML Title"
slot = "main"
entry = "panels/clash.html"
"#,
            )
            .unwrap();

            // 2. Untrusted / disabled isolation using the exact same valid plugin fixture across 3 states:
            //    (a) trusted + enabled -> mounted with panel
            //    (b) untrusted workspace -> excluded
            //    (c) trusted + explicitly disabled -> excluded
            let iso_dir = tempfile::tempdir().unwrap();
            let iso_plugin = iso_dir.path().join(".mare/plugins/iso-ui");
            std::fs::create_dir_all(iso_plugin.join("dist/panels")).unwrap();
            std::fs::write(iso_plugin.join("dist/index.html"), "<html>iso</html>").unwrap();
            std::fs::write(iso_plugin.join("dist/panels/overview.html"), "<html>iso-panel</html>").unwrap();
            std::fs::write(
                iso_plugin.join("web-build.json"),
                build_manifest_for_dir("iso-ui", &iso_plugin.join("dist"), None, None),
            )
            .unwrap();
            std::fs::write(
                iso_plugin.join("mare-plugin.toml"),
                r#"
name = "iso-ui"
[web]
dir = "dist"
build_manifest = "web-build.json"
[[web.panels]]
panel_id = "overview"
title = "Iso Overview"
slot = "sidebar"
entry = "panels/overview.html"
"#,
            )
            .unwrap();
            std::fs::write(iso_plugin.join("init.lua"), "return { name = \"iso-ui\", apply = function() end }\n")
                .unwrap();

            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();

            let conflicts = manager.web().panel_conflicts();
            assert_eq!(conflicts.len(), 1, "expected 1 panel_conflict: {conflicts:?}");
            assert_eq!(conflicts[0].code, "webserver.panel_conflict");
            assert_eq!(conflicts[0].plugin, "dual-decl");
            assert_eq!(conflicts[0].panel_id, "clash");
            assert!(
                rt.host.kernel.problems().iter().any(|p| p.contains("webserver.panel_conflict")),
                "kernel problems must surface webserver.panel_conflict: {:?}",
                rt.host.kernel.problems()
            );

            let snap = manager.web().assets_snapshot();
            let dual = snap.iter().find(|a| a.plugin.as_deref() == Some("dual-decl")).expect("dual-decl mounted");
            let published_ids: Vec<&str> = dual.panels.iter().map(|p| p.panel_id.as_str()).collect();
            assert_eq!(published_ids, vec!["same"], "conflicting panel must not be published");
            assert!(!snap.iter().any(|a| a.plugin.as_deref() == Some("iso-ui")));

            // Conflicting build_manifest declarations from same source also emit webserver.panel_conflict.
            let bm_dir = dir.path().join(".mare/plugins/bm-clash");
            std::fs::create_dir_all(bm_dir.join("dist")).unwrap();
            std::fs::write(bm_dir.join("dist/index.html"), "<html>bm</html>").unwrap();
            std::fs::write(
                bm_dir.join("init.lua"),
                r#"return { name = "bm-clash", web = { dir = "dist", build_manifest = "a.json" }, apply = function() end }"#,
            )
            .unwrap();
            std::fs::write(
                bm_dir.join("mare-plugin.toml"),
                "name = \"bm-clash\"\n[web]\ndir = \"dist\"\nbuild_manifest = \"b.json\"\n",
            )
            .unwrap();
            let manager_bm = mare_host::HostManager::new();
            let _rt_bm = manager_bm.create_session(opts).await.unwrap();
            let bm_conflicts = manager_bm.web().panel_conflicts();
            assert!(
                bm_conflicts
                    .iter()
                    .any(|c| c.code == "webserver.panel_conflict" && c.plugin == "bm-clash" && c.panel_id == "*"),
                "conflicting build_manifest must emit webserver.panel_conflict: {bm_conflicts:?}"
            );
            let _ = manager_bm.shutdown_all().await;

            let opts_iso_trusted = HostOptions {
                cwd: iso_dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager_trusted = mare_host::HostManager::new();
            let _rt_t = manager_trusted.create_session(opts_iso_trusted).await.unwrap();
            let trusted_snap = manager_trusted.web().assets_snapshot();
            let iso_mounted = trusted_snap
                .iter()
                .find(|a| a.plugin.as_deref() == Some("iso-ui"))
                .expect("trusted + enabled fixture must mount");
            assert_eq!(iso_mounted.panels.len(), 1);
            assert_eq!(iso_mounted.panels[0].panel_id, "overview");

            let opts_untrusted = HostOptions {
                cwd: iso_dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                }),
                load_init: false,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager2 = mare_host::HostManager::new();
            let _rt2 = manager2.create_session(opts_untrusted).await.unwrap();
            assert!(
                !manager2.web().assets_snapshot().iter().any(|a| a.plugin.as_deref() == Some("iso-ui")),
                "untrusted project must not activate web manifest"
            );

            let opts_disabled = HostOptions {
                cwd: iso_dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "enabled": false },
                        "iso-ui": { "enabled": false },
                    },
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager_disabled = mare_host::HostManager::new();
            let _rt_d = manager_disabled.create_session(opts_disabled).await.unwrap();
            assert!(
                !manager_disabled.web().assets_snapshot().iter().any(|a| a.plugin.as_deref() == Some("iso-ui")),
                "explicitly disabled plugin must not activate web manifest"
            );

            let _ = manager.shutdown_all().await;
            let _ = manager_trusted.shutdown_all().await;
            let _ = manager2.shutdown_all().await;
            let _ = manager_disabled.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn multi_session_shared_mount_generation_upgrade_and_cross_host_panel_uniqueness() {
    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home = crate::rpc::rpc_harness::EnvGuard::set("MARE_HOME", home.path());

            // Multi-session shared mount upgrades generation (`asset_epoch`, snapshot,
            // panels, and provenance metadata) atomically without hitting `asset_conflict`.
            let ws_shared = tempfile::tempdir().unwrap();
            let shared_plugin = ws_shared.path().join(".mare/plugins/shared-gen");
            std::fs::create_dir_all(shared_plugin.join("dist/panels")).unwrap();
            std::fs::write(shared_plugin.join("dist/index.html"), "<html>v1</html>").unwrap();
            std::fs::write(shared_plugin.join("dist/panels/main.html"), "<html>panel-v1</html>").unwrap();
            std::fs::write(
                shared_plugin.join("web-build.json"),
                build_manifest_for_dir("shared-gen", &shared_plugin.join("dist"), None, None),
            )
            .unwrap();
            std::fs::write(
                shared_plugin.join("init.lua"),
                "return { name = \"shared-gen\", apply = function() end }\n",
            )
            .unwrap();
            std::fs::write(
                shared_plugin.join("mare-plugin.toml"),
                r#"
name = "shared-gen"
[web]
dir = "dist"
build_manifest = "web-build.json"
[[web.panels]]
panel_id = "main"
title = "Main V1"
slot = "main"
entry = "panels/main.html"
"#,
            )
            .unwrap();
            git(ws_shared.path(), &["init", "-b", "main"]);
            git(ws_shared.path(), &["add", "-A"]);
            git(ws_shared.path(), &["commit", "-q", "-m", "v1"]);
            let commit1 = git(ws_shared.path(), &["rev-parse", "HEAD"]);

            let opts_shared = HostOptions {
                cwd: ws_shared.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts_shared.clone()).await.unwrap();
            let sid1 = rt1.session_id.clone();
            let rt2 = manager.create_session(opts_shared).await.unwrap();
            let sid2 = rt2.session_id.clone();

            let gen1 = manager
                .web()
                .assets_snapshot()
                .into_iter()
                .find(|a| a.plugin.as_deref() == Some("shared-gen"))
                .expect("shared-gen gen1 mounted");
            assert_eq!(gen1.owners.len(), 2);
            assert_eq!(gen1.commit.as_deref(), Some(commit1.as_str()));
            let d1_hex = gen1.verified_index.as_ref().unwrap().dist_hex.clone();

            // Mutate dist + manifest + git commit (provenance_status stays `local_dev`, commit metadata changes!).
            std::fs::write(shared_plugin.join("dist/index.html"), "<html>v2</html>").unwrap();
            std::fs::write(shared_plugin.join("dist/panels/main.html"), "<html>panel-v2</html>").unwrap();
            std::fs::write(shared_plugin.join("dist/panels/extra.html"), "<html>panel-extra</html>").unwrap();
            std::fs::write(
                shared_plugin.join("web-build.json"),
                build_manifest_for_dir("shared-gen", &shared_plugin.join("dist"), None, None),
            )
            .unwrap();
            std::fs::write(
                shared_plugin.join("mare-plugin.toml"),
                r#"
name = "shared-gen"
[web]
dir = "dist"
build_manifest = "web-build.json"
[[web.panels]]
panel_id = "main"
title = "Main V2"
slot = "main"
entry = "panels/main.html"
[[web.panels]]
panel_id = "extra"
title = "Extra"
slot = "sidebar"
entry = "panels/extra.html"
"#,
            )
            .unwrap();
            git(ws_shared.path(), &["add", "-A"]);
            git(ws_shared.path(), &["commit", "-q", "-m", "v2"]);
            let commit2 = git(ws_shared.path(), &["rev-parse", "HEAD"]);
            assert_ne!(commit1, commit2);

            // Session 1 syncs while session 2 still shares the mount -> upgrades atomically, zero asset_conflict.
            rt1.host.sync_web_assets();
            assert!(
                !rt1.host.kernel.problems().iter().any(|p| p.contains("asset_conflict")),
                "shared mount reload must not fail with asset_conflict: {:?}",
                rt1.host.kernel.problems()
            );

            let gen2 = manager
                .web()
                .assets_snapshot()
                .into_iter()
                .find(|a| a.plugin.as_deref() == Some("shared-gen"))
                .expect("shared-gen gen2 mounted");
            assert_ne!(gen2.asset_epoch, gen1.asset_epoch, "asset_epoch must rotate on generation upgrade");
            assert_ne!(gen2.dist_digest, gen1.dist_digest, "dist_digest must update to gen2");
            assert_eq!(gen2.commit.as_deref(), Some(commit2.as_str()), "commit provenance must update to commit2");
            assert_eq!(gen2.panels.len(), 2, "panels must update to gen2");
            assert_eq!(gen2.owners.len(), 2, "both active hosts must retain ownership across upgrade");

            let d2_hex = gen2.verified_index.as_ref().unwrap().dist_hex.clone();
            assert!(
                matches!(
                    manager.web().resolve_asset("GET", &format!("/_mare/assets/v1/{d1_hex}/panels/main.html")),
                    mare_host::AssetResolve::NotFound
                ),
                "old generation dist_hex must no longer resolve"
            );
            match manager.web().resolve_asset("GET", &format!("/_mare/assets/v1/{d2_hex}/panels/main.html")) {
                mare_host::AssetResolve::File { bytes, .. } => {
                    assert_eq!(String::from_utf8_lossy(&bytes), "<html>panel-v2</html>");
                }
                other => panic!("expected gen2 panel bytes, got {other:?}"),
            }

            // Closing session 1 preserves gen2 via session 2's inherited ownership; closing session 2 removes it.
            manager.close_session(&sid1).await.unwrap();
            assert!(
                matches!(
                    manager.web().resolve_asset("GET", &format!("/_mare/assets/v1/{d2_hex}/panels/main.html")),
                    mare_host::AssetResolve::File { .. }
                ),
                "gen2 must stay alive while co-owner session 2 remains active"
            );
            manager.close_session(&sid2).await.unwrap();
            assert!(
                !manager.web().assets_snapshot().iter().any(|a| a.plugin.as_deref() == Some("shared-gen")),
                "mount must be removed once last co-owner session closes"
            );

            // Multi-session Lua `def.web` lifecycle: reloading one co-owner via `reload_all()`
            // upgrades the shared mount, and a subsequent `reload_config()` on an un-reloaded
            // co-owner holding the stale Lua definition must not downgrade the newer generation.
            let ws_lua = tempfile::tempdir().unwrap();
            let lua_plugin = ws_lua.path().join(".mare/plugins/lua-gen");
            std::fs::create_dir_all(lua_plugin.join("dist/panels")).unwrap();
            std::fs::write(lua_plugin.join("dist/index.html"), "<html>lua-v1</html>").unwrap();
            std::fs::write(lua_plugin.join("dist/panels/p1.html"), "<html>p1</html>").unwrap();
            std::fs::write(
                lua_plugin.join("web-build.json"),
                build_manifest_for_dir("lua-gen", &lua_plugin.join("dist"), None, None),
            )
            .unwrap();
            std::fs::write(
                lua_plugin.join("init.lua"),
                r#"return {
  name = "lua-gen",
  web = {
    dir = "dist",
    build_manifest = "web-build.json",
    panels = {
      { panel_id = "p1", title = "P1", slot = "sidebar", entry = "panels/p1.html" },
    },
  },
  apply = function() end,
}"#,
            )
            .unwrap();
            std::fs::create_dir_all(home.path().join("config")).unwrap();
            std::fs::write(
                home.path().join("config/init.lua"),
                "mare.setup { model = \"faux/echo\", plugins = { permissions = { enabled = false } } }\n",
            )
            .unwrap();
            let opts_lua = HostOptions {
                cwd: ws_lua.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                }),
                load_init: true,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let rt_lua1 = manager.create_session(opts_lua.clone()).await.unwrap();
            let sid_lua1 = rt_lua1.session_id.clone();
            let rt_lua2 = manager.create_session(opts_lua).await.unwrap();
            let sid_lua2 = rt_lua2.session_id.clone();
            let lua_gen1 = manager
                .web()
                .assets_snapshot()
                .into_iter()
                .find(|a| a.plugin.as_deref() == Some("lua-gen"))
                .expect("lua-gen gen1 mounted");
            assert_eq!(lua_gen1.panels.len(), 1);
            assert_eq!(lua_gen1.owners.len(), 2);

            // Earlier-booted host 1 (with lower `def_revision` than host 2) shares the identical Lua source
            // hash: updating dist/web-build.json on disk without touching `init.lua` and running `reload_config()`
            // on host 1 MUST upgrade the shared mount cleanly.
            std::fs::write(lua_plugin.join("dist/index.html"), "<html>lua-v1-dist-refresh</html>").unwrap();
            std::fs::write(
                lua_plugin.join("web-build.json"),
                build_manifest_for_dir("lua-gen", &lua_plugin.join("dist"), None, None),
            )
            .unwrap();
            let _ = rt_lua1.host.reload_config().await.unwrap();
            let lua_gen_disk = manager
                .web()
                .assets_snapshot()
                .into_iter()
                .find(|a| a.plugin.as_deref() == Some("lua-gen"))
                .expect("lua-gen disk upgrade mounted");
            assert_ne!(lua_gen_disk.asset_epoch, lua_gen1.asset_epoch);
            assert_ne!(lua_gen_disk.dist_digest, lua_gen1.dist_digest);
            assert_eq!(lua_gen_disk.owners.len(), 2);

            // Update Lua `def.web` + dist + manifest on disk and reload host 1 via real `reload_all()`.
            std::fs::write(lua_plugin.join("dist/panels/p2.html"), "<html>p2</html>").unwrap();
            std::fs::write(
                lua_plugin.join("web-build.json"),
                build_manifest_for_dir("lua-gen", &lua_plugin.join("dist"), None, None),
            )
            .unwrap();
            std::fs::write(
                lua_plugin.join("init.lua"),
                r#"return {
  name = "lua-gen",
  web = {
    dir = "dist",
    build_manifest = "web-build.json",
    panels = {
      { panel_id = "p1", title = "P1", slot = "sidebar", entry = "panels/p1.html" },
      { panel_id = "p2", title = "P2", slot = "main", entry = "panels/p2.html" },
    },
  },
  apply = function() end,
}"#,
            )
            .unwrap();
            let _ = rt_lua1.host.reload_all().await.unwrap();
            let lua_gen2 = manager
                .web()
                .assets_snapshot()
                .into_iter()
                .find(|a| a.plugin.as_deref() == Some("lua-gen"))
                .expect("lua-gen gen2 mounted");
            assert_ne!(lua_gen2.asset_epoch, lua_gen1.asset_epoch);
            assert_ne!(lua_gen2.dist_digest, lua_gen1.dist_digest);
            assert_eq!(lua_gen2.panels.len(), 2);

            // Un-reloaded co-owner host 2 calls `reload_config()` (still holding older Lua `def.web`):
            // authoritative gen2 snapshot, panels, and asset_epoch must NOT be downgraded to gen1.
            let _ = rt_lua2.host.reload_config().await.unwrap();
            let lua_after_stale_sync = manager
                .web()
                .assets_snapshot()
                .into_iter()
                .find(|a| a.plugin.as_deref() == Some("lua-gen"))
                .expect("lua-gen stays mounted");
            assert_eq!(lua_after_stale_sync.asset_epoch, lua_gen2.asset_epoch);
            assert_eq!(lua_after_stale_sync.dist_digest, lua_gen2.dist_digest);
            assert_eq!(lua_after_stale_sync.panels.len(), 2);
            assert_eq!(lua_after_stale_sync.owners.len(), 2);

            // Move `[web]` from `init.lua` to `mare-plugin.toml` (`from_lua: false`) and reload host 1;
            // un-reloaded host 2 (still holding old `init.lua` `def.web`) running `reload_config()` must
            // NOT downgrade back to the stale Lua definition.
            std::fs::write(lua_plugin.join("dist/panels/toml_only.html"), "<html>toml</html>").unwrap();
            std::fs::write(
                lua_plugin.join("web-build.json"),
                build_manifest_for_dir("lua-gen", &lua_plugin.join("dist"), None, None),
            )
            .unwrap();
            std::fs::write(
                lua_plugin.join("init.lua"),
                "return { name = \"lua-gen\", apply = function() end }\n",
            )
            .unwrap();
            std::fs::write(
                lua_plugin.join("mare-plugin.toml"),
                r#"
name = "lua-gen"
[web]
dir = "dist"
build_manifest = "web-build.json"
[[web.panels]]
panel_id = "toml_only"
title = "TOML Only"
slot = "main"
entry = "panels/toml_only.html"
"#,
            )
            .unwrap();
            let _ = rt_lua1.host.reload_all().await.unwrap();
            let lua_gen3 = manager
                .web()
                .assets_snapshot()
                .into_iter()
                .find(|a| a.plugin.as_deref() == Some("lua-gen"))
                .expect("lua-gen moved to TOML mounted");
            assert_ne!(lua_gen3.asset_epoch, lua_gen2.asset_epoch);
            assert_eq!(
                lua_gen3.panels.iter().map(|p| p.panel_id.as_str()).collect::<Vec<_>>(),
                vec!["toml_only"]
            );

            let _ = rt_lua2.host.reload_config().await.unwrap();
            let lua_after_toml_move = manager
                .web()
                .assets_snapshot()
                .into_iter()
                .find(|a| a.plugin.as_deref() == Some("lua-gen"))
                .expect("lua-gen stays on TOML generation");
            assert_eq!(lua_after_toml_move.asset_epoch, lua_gen3.asset_epoch);
            assert_eq!(lua_after_toml_move.dist_digest, lua_gen3.dist_digest);
            assert_eq!(
                lua_after_toml_move.panels.iter().map(|p| p.panel_id.as_str()).collect::<Vec<_>>(),
                vec!["toml_only"]
            );
            assert_eq!(lua_after_toml_move.owners.len(), 2);

            manager.close_session(&sid_lua1).await.unwrap();
            manager.close_session(&sid_lua2).await.unwrap();

            // HostManager-wide panel uniqueness across distinct hosts, sources, and prefixes.
            let ws_a = tempfile::tempdir().unwrap();
            let pa = ws_a.path().join(".mare/plugins/cross-ui");
            std::fs::create_dir_all(pa.join("dist/panels")).unwrap();
            std::fs::write(pa.join("dist/index.html"), "<html>a</html>").unwrap();
            std::fs::write(pa.join("dist/panels/overview.html"), "<html>a-panel</html>").unwrap();
            std::fs::write(
                pa.join("init.lua"),
                r#"return {
  name = "cross-ui",
  web = {
    dir = "dist",
    prefix = "/ui-a",
    panels = { { panel_id = "overview", title = "A", slot = "sidebar", entry = "panels/overview.html" } },
  },
  apply = function() end,
}"#,
            )
            .unwrap();

            let ws_b = tempfile::tempdir().unwrap();
            let pb = ws_b.path().join(".mare/plugins/cross-ui");
            std::fs::create_dir_all(pb.join("dist/panels")).unwrap();
            std::fs::write(pb.join("dist/index.html"), "<html>b</html>").unwrap();
            std::fs::write(pb.join("dist/panels/overview.html"), "<html>b-panel</html>").unwrap();
            std::fs::write(
                pb.join("init.lua"),
                r#"return {
  name = "cross-ui",
  web = {
    dir = "dist",
    prefix = "/ui-b",
    panels = { { panel_id = "overview", title = "B", slot = "sidebar", entry = "panels/overview.html" } },
  },
  apply = function() end,
}"#,
            )
            .unwrap();

            let ws_c = tempfile::tempdir().unwrap();
            let pc = ws_c.path().join(".mare/plugins/unrelated-ui");
            std::fs::create_dir_all(pc.join("dist")).unwrap();
            std::fs::write(pc.join("dist/index.html"), "<html>c</html>").unwrap();
            std::fs::write(
                pc.join("init.lua"),
                r#"return { name = "unrelated-ui", web = { dir = "dist" }, apply = function() end }"#,
            )
            .unwrap();

            let make_opts = |cwd: &std::path::Path| HostOptions {
                cwd: cwd.to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };

            let rta = manager.create_session(make_opts(ws_a.path())).await.unwrap();
            assert!(manager.web().panel_conflicts().is_empty());
            let epoch_a_initial =
                manager.web().assets_snapshot().into_iter().find(|a| a.prefix == "/ui-a").unwrap().asset_epoch;

            let rtb = manager.create_session(make_opts(ws_b.path())).await.unwrap();
            let sidb = rtb.session_id.clone();
            let conflicts = manager.web().panel_conflicts();
            assert!(
                conflicts.iter().any(|c| c.code == "webserver.panel_conflict"
                    && c.plugin == "cross-ui"
                    && c.panel_id == "overview"),
                "cross-host panel conflict must be reported across distinct prefixes: {conflicts:?}"
            );
            assert!(
                rta.host.kernel.problems().iter().any(|p| p.contains("webserver.panel_conflict")),
                "first host kernel must also surface webserver.panel_conflict on cross-host collision"
            );
            assert!(
                rtb.host.kernel.problems().iter().any(|p| p.contains("webserver.panel_conflict")),
                "second host kernel must surface webserver.panel_conflict"
            );
            let snap_both = manager.web().assets_snapshot();
            let ma = snap_both.iter().find(|a| a.prefix == "/ui-a").unwrap();
            let mb = snap_both.iter().find(|a| a.prefix == "/ui-b").unwrap();
            assert!(ma.panels.is_empty(), "mount A must quarantine conflicting panel: {ma:?}");
            assert!(mb.panels.is_empty(), "mount B must quarantine conflicting panel: {mb:?}");
            assert_ne!(ma.asset_epoch, epoch_a_initial, "quarantining mount A must rotate asset_epoch");

            // Even while quarantined from `panels` discovery, HTTP panel security classification must still
            // enforce non-loopback TLS (403 on plain HTTP non-loopback, 200 on non-loopback TLS).
            let conflict_token = "conflict-panel-tls-test-token-01234567";
            let conflict_opts = HostOptions {
                cwd: ws_a.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": conflict_token,
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let conflict_rpc = RpcRuntime::new(
                manager.clone(),
                conflict_opts,
                rta.host.clone(),
                Some(rta.session_id.clone()),
                false,
            );
            let remote_bind: SocketAddr = "192.0.2.10:8443".parse().unwrap();
            let remote_peer: SocketAddr = "192.0.2.99:54321".parse().unwrap();
            let quarantined_panel_req = format!(
                "GET /ui-a/panels/overview.html HTTP/1.1\r\nHost: {remote_bind}\r\nAuthorization: Bearer {conflict_token}\r\nConnection: close\r\n\r\n"
            );
            let plain_quarantined = duplex_http_request(
                conflict_rpc.clone(),
                conflict_token,
                remote_bind,
                remote_peer,
                false,
                false,
                &quarantined_panel_req,
            )
            .await;
            assert!(
                plain_quarantined.starts_with("HTTP/1.1 200"),
                "quarantined panel entry on non-loopback plain HTTP now serves with CSP sandbox: {plain_quarantined}"
            );
            let tls_quarantined = duplex_http_request(
                conflict_rpc,
                conflict_token,
                remote_bind,
                remote_peer,
                false,
                true,
                &quarantined_panel_req,
            )
            .await;
            assert!(
                tls_quarantined.starts_with("HTTP/1.1 200"),
                "quarantined panel entry must still be allowed on non-loopback TLS: {tls_quarantined}"
            );

            // Unrelated host C syncing must NOT wipe existing conflict diagnostics or get spurious problems.
            let rtc = manager.create_session(make_opts(ws_c.path())).await.unwrap();
            assert!(
                manager.web().panel_conflicts().iter().any(|c| c.plugin == "cross-ui" && c.panel_id == "overview"),
                "unrelated host sync must not clear existing HostManager panel_conflicts"
            );
            assert!(!rtc.host.kernel.problems().iter().any(|p| p.contains("webserver.panel_conflict")));

            // Closing host B must clear registry diagnostics, clear surviving host A's kernel problem,
            // restore mount A's panel, and rotate mount A's asset_epoch again.
            manager.close_session(&sidb).await.unwrap();
            assert!(
                manager.web().panel_conflicts().is_empty(),
                "conflict must clear after closing conflicting host B: {:?}",
                manager.web().panel_conflicts()
            );
            assert!(
                !rta.host.kernel.problems().iter().any(|p| p.contains("webserver.panel_conflict")),
                "surviving host A kernel problems must clear once conflict resolves: {:?}",
                rta.host.kernel.problems()
            );
            let ma_recovered = manager
                .web()
                .assets_snapshot()
                .into_iter()
                .find(|a| a.prefix == "/ui-a")
                .expect("mount A still active");
            assert_eq!(ma_recovered.panels.len(), 1);
            assert_eq!(ma_recovered.panels[0].panel_id, "overview");
            assert_ne!(
                ma_recovered.asset_epoch, ma.asset_epoch,
                "recovering mount A's panel set must rotate asset_epoch"
            );

            // Direct `unregister_asset()` recovery: re-introduce conflict via host B, then unregister B's mount.
            let rtb2 = manager.create_session(make_opts(ws_b.path())).await.unwrap();
            let mb2_id = manager
                .web()
                .assets_snapshot()
                .into_iter()
                .find(|a| a.prefix == "/ui-b")
                .expect("mount B2 active")
                .asset_id;
            assert!(!manager.web().panel_conflicts().is_empty());
            assert!(rta.host.kernel.problems().iter().any(|p| p.contains("webserver.panel_conflict")));
            assert!(manager.web().unregister_asset(&mb2_id));
            assert!(manager.web().panel_conflicts().is_empty());
            assert!(!rta.host.kernel.problems().iter().any(|p| p.contains("webserver.panel_conflict")));
            let ma_unreg_recovered = manager.web().assets_snapshot().into_iter().find(|a| a.prefix == "/ui-a").unwrap();
            assert_eq!(ma_unreg_recovered.panels.len(), 1);
            let _ = rtb2.host.instance_id;

            // Multi-host same-source diagnostic persistence across independent hosts.
            let ws_dual = tempfile::tempdir().unwrap();
            let pdual = ws_dual.path().join(".mare/plugins/dual-persist");
            std::fs::create_dir_all(pdual.join("dist/panels")).unwrap();
            std::fs::write(pdual.join("dist/index.html"), "<html>d</html>").unwrap();
            std::fs::write(pdual.join("dist/panels/c.html"), "<html>c</html>").unwrap();
            std::fs::write(
                pdual.join("init.lua"),
                r#"return {
  name = "dual-persist",
  web = { dir = "dist", panels = { { panel_id = "c", title = "Lua", slot = "main", entry = "panels/c.html" } } },
  apply = function() end,
}"#,
            )
            .unwrap();
            std::fs::write(
                pdual.join("mare-plugin.toml"),
                "name = \"dual-persist\"\n[web]\ndir = \"dist\"\n[[web.panels]]\npanel_id = \"c\"\ntitle = \"TOML\"\nslot = \"main\"\nentry = \"panels/c.html\"\n",
            )
            .unwrap();
            let rt_d1 = manager.create_session(make_opts(ws_dual.path())).await.unwrap();
            let sid_d1 = rt_d1.session_id.clone();
            let rt_d2 = manager.create_session(make_opts(ws_dual.path())).await.unwrap();
            let sid_d2 = rt_d2.session_id.clone();
            assert!(manager.web().panel_conflicts().iter().any(|c| c.plugin == "dual-persist" && c.panel_id == "c"));
            manager.close_session(&sid_d1).await.unwrap();
            assert!(
                manager.web().panel_conflicts().iter().any(|c| c.plugin == "dual-persist" && c.panel_id == "c"),
                "closing one host must preserve same_source_conflicts while second host remains open"
            );
            assert!(rt_d2.host.kernel.problems().iter().any(|p| p.contains("webserver.panel_conflict")));
            manager.close_session(&sid_d2).await.unwrap();
            assert!(
                !manager.web().panel_conflicts().iter().any(|c| c.plugin == "dual-persist"),
                "same_source_conflicts must clear after last affected host closes"
            );

            let _ = manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn provenance_and_list_assets_states_and_build_manifest_verification() {
    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home = crate::rpc::rpc_harness::EnvGuard::set("MARE_HOME", home.path());

            let source_commit = "0123456789abcdef0123456789abcdef01234567";

            // 1. Release-verified git package (tagged v1.0.0) with a TOML-only subplugin
            let rel_repo = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(rel_repo.path().join("dist/panels")).unwrap();
            std::fs::write(rel_repo.path().join("dist/index.html"), "<html>rel</html>").unwrap();
            std::fs::write(rel_repo.path().join("dist/panels/overview.html"), "<html>p</html>").unwrap();
            std::fs::write(
                rel_repo.path().join("web-build.json"),
                build_manifest_for_dir("me/rel-ui", &rel_repo.path().join("dist"), Some(source_commit), Some("v1.0.0")),
            )
            .unwrap();
            let sub_dir = rel_repo.path().join("plugins/sub-ui");
            std::fs::create_dir_all(sub_dir.join("dist")).unwrap();
            std::fs::write(sub_dir.join("dist/index.html"), "<html>sub</html>").unwrap();
            std::fs::write(
                sub_dir.join("web-build.json"),
                build_manifest_for_dir("sub-ui", &sub_dir.join("dist"), Some(source_commit), Some("v1.0.0")),
            )
            .unwrap();
            std::fs::write(sub_dir.join("init.lua"), "return { name = \"sub-ui\", apply = function() end }\n").unwrap();
            std::fs::write(
                sub_dir.join("mare-plugin.toml"),
                "name = \"sub-ui\"\n[web]\ndir = \"dist\"\nbuild_manifest = \"web-build.json\"\n",
            )
            .unwrap();
            std::fs::write(
                rel_repo.path().join("mare-plugin.toml"),
                r#"
name = "rel-ui"
plugins = ["plugins/sub-ui"]
[web]
dir = "dist"
build_manifest = "web-build.json"
[[web.panels]]
panel_id = "overview"
title = "Overview"
slot = "sidebar"
entry = "panels/overview.html"
"#,
            )
            .unwrap();
            git(rel_repo.path(), &["init", "-b", "main"]);
            git(rel_repo.path(), &["add", "-A"]);
            git(rel_repo.path(), &["commit", "-q", "-m", "release v1.0.0"]);
            git(rel_repo.path(), &["tag", "-a", "v1.0.0", "-m", "v1.0.0"]);
            let rel_head = git(rel_repo.path(), &["rev-parse", "HEAD"]);

            // 2. Commit-pinned git package (no release_tag)
            let pin_repo = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(pin_repo.path().join("dist")).unwrap();
            std::fs::write(pin_repo.path().join("dist/index.html"), "<html>pin</html>").unwrap();
            std::fs::write(
                pin_repo.path().join("web-build.json"),
                build_manifest_for_dir("me/pin-ui", &pin_repo.path().join("dist"), Some(source_commit), None),
            )
            .unwrap();
            std::fs::write(
                pin_repo.path().join("mare-plugin.toml"),
                "name = \"pin-ui\"\n[web]\ndir = \"dist\"\nbuild_manifest = \"web-build.json\"\n",
            )
            .unwrap();
            git(pin_repo.path(), &["init", "-b", "main"]);
            git(pin_repo.path(), &["add", "-A"]);
            git(pin_repo.path(), &["commit", "-q", "-m", "pin commit"]);
            let pin_head = git(pin_repo.path(), &["rev-parse", "HEAD"]);

            // 3. Legacy unverified git package (no web-build.json)
            let leg_repo = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(leg_repo.path().join("dist")).unwrap();
            std::fs::write(leg_repo.path().join("dist/index.html"), "<html>legacy</html>").unwrap();
            std::fs::write(leg_repo.path().join("mare-plugin.toml"), "name = \"leg-ui\"\n[web]\ndir = \"dist\"\n")
                .unwrap();
            git(leg_repo.path(), &["init", "-b", "main"]);
            git(leg_repo.path(), &["add", "-A"]);
            git(leg_repo.path(), &["commit", "-q", "-m", "legacy"]);

            // 4. Local directory plugin WITHOUT git (must omit `dirty`!)
            let local_cwd = tempfile::tempdir().unwrap();
            let local_plugin = local_cwd.path().join(".mare/plugins/local-ui");
            std::fs::create_dir_all(local_plugin.join("dist")).unwrap();
            std::fs::write(local_plugin.join("dist/index.html"), "<html>local</html>").unwrap();
            std::fs::write(
                local_plugin.join("init.lua"),
                "return { name = \"local-ui\", web = { dir = \"dist\" }, apply = function() end }\n",
            )
            .unwrap();

            let cfg = json!({
                "model": "faux/echo",
                "plugins": {
                    "permissions": { "enabled": false },
                    "allow_insecure": true,
                },
                "packages": [
                    { "name": "me/rel-ui", "url": rel_repo.path().to_string_lossy(), "version": "1.0.0" },
                    { "name": "me/pin-ui", "url": pin_repo.path().to_string_lossy(), "commit": pin_head },
                    { "name": "me/leg-ui", "url": leg_repo.path().to_string_lossy(), "branch": "main" },
                ]
            });
            mare_plugin_manager::sync(&cfg, &mut |_| {}).unwrap();

            let opts = HostOptions {
                cwd: local_cwd.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: cfg.clone(),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let _rt = manager.create_session(opts.clone()).await.unwrap();

            let assets = manager.web().list_assets();
            let by_plugin = |name: &str| -> J {
                assets
                    .iter()
                    .find(|a| a["plugin"].as_str() == Some(name))
                    .cloned()
                    .unwrap_or_else(|| panic!("missing asset for `{name}` in {assets:?}"))
            };

            let rel_a = by_plugin("me/rel-ui");
            assert_eq!(rel_a["dir"], "dist", "declarative package list_assets must hide physical dir: {rel_a}");
            assert_eq!(rel_a["provenance_status"], "release_verified", "{rel_a}");
            assert_eq!(rel_a["content_hash_status"], "matched", "{rel_a}");
            assert_eq!(rel_a["commit"], rel_head, "{rel_a}");
            assert_eq!(rel_a["locked_commit"], rel_head, "{rel_a}");
            assert_eq!(rel_a["local"], false, "{rel_a}");
            assert_eq!(rel_a["dirty"], false, "{rel_a}");
            assert_eq!(rel_a["source_commit"], source_commit, "{rel_a}");
            assert_eq!(rel_a["release_tag"], "v1.0.0", "{rel_a}");
            assert!(rel_a["dist_digest"].as_str().is_some_and(|s| s.starts_with("sha256:")), "{rel_a}");
            assert!(rel_a["asset_epoch"].as_str().is_some_and(|s| !s.is_empty()), "{rel_a}");

            // Subplugin mare-plugin.toml inside installed git package must inherit package provenance, not local_dev.
            let sub_a = by_plugin("sub-ui");
            assert_eq!(sub_a["provenance_status"], "release_verified", "{sub_a}");
            assert_eq!(sub_a["content_hash_status"], "matched", "{sub_a}");
            assert_eq!(sub_a["commit"], rel_head, "{sub_a}");
            assert_eq!(sub_a["locked_commit"], rel_head, "{sub_a}");
            assert_eq!(sub_a["local"], false, "{sub_a}");
            assert_eq!(sub_a["release_tag"], "v1.0.0", "{sub_a}");

            let pin_a = by_plugin("me/pin-ui");
            assert_eq!(pin_a["provenance_status"], "commit_pin", "{pin_a}");
            assert_eq!(pin_a["content_hash_status"], "matched", "{pin_a}");
            assert!(pin_a.get("release_tag").is_none(), "commit_pin must not invent release_tag: {pin_a}");

            let leg_a = by_plugin("me/leg-ui");
            assert_eq!(leg_a["provenance_status"], "unverified", "{leg_a}");
            assert_eq!(leg_a["content_hash_status"], "matched", "{leg_a}");
            assert!(leg_a.get("dist_digest").is_none());

            let loc_a = by_plugin("local-ui");
            assert_eq!(loc_a["provenance_status"], "local_dev", "{loc_a}");
            assert_eq!(loc_a["local"], true, "{loc_a}");
            assert_eq!(loc_a["content_hash_status"], "absent", "{loc_a}");
            assert!(loc_a.get("dirty").is_none(), "local directory without git metadata must omit `dirty`: {loc_a}");

            // Tamper with pin-ui's installed checkout dist/index.html -> web-build.json fails -> mismatch & refused!
            let pin_checkout = mare_plugin_manager::checkout_dir(&pin_repo.path().to_string_lossy());
            std::fs::write(pin_checkout.join("dist/index.html"), "<html>tampered</html>").unwrap();
            let manager_tampered = mare_host::HostManager::new();
            let _rt_t = manager_tampered.create_session(opts).await.unwrap();
            let assets_t = manager_tampered.web().list_assets();
            let pin_t = assets_t.iter().find(|a| a["plugin"].as_str() == Some("me/pin-ui")).unwrap();
            assert_eq!(pin_t["provenance_status"], "mismatch", "{pin_t}");
            assert!(pin_t.get("dist_digest").is_none(), "failed generation must not advertise dist_digest: {pin_t}");
            assert!(
                matches!(
                    manager_tampered.web().resolve_asset("GET", "/packages/me-pin-ui/index.html"),
                    mare_host::AssetResolve::NotFound
                ),
                "tampered generation must refuse serving files"
            );

            let _ = manager.shutdown_all().await;
            let _ = manager_tampered.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn http_mime_etag_304_head_cache_control_reserved_namespace_and_non_loopback_tls() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let plugin_dir = dir.path().join(".mare/plugins/media-ui");
            let dist_dir = plugin_dir.join("dist");
            std::fs::create_dir_all(dist_dir.join("panels")).unwrap();
            std::fs::create_dir_all(dist_dir.join("assets")).unwrap();

            std::fs::write(dist_dir.join("index.html"), "<html>fallback</html>").unwrap();
            std::fs::write(dist_dir.join("panels/overview.html"), "<html>panel</html>").unwrap();
            std::fs::write(dist_dir.join("assets/app.12345.js"), "console.log(1);").unwrap();
            std::fs::write(dist_dir.join("assets/f.woff2"), b"woff2").unwrap();
            std::fs::write(dist_dir.join("assets/f.woff"), b"woff").unwrap();
            std::fs::write(dist_dir.join("assets/f.ttf"), b"ttf").unwrap();
            std::fs::write(dist_dir.join("assets/f.otf"), b"otf").unwrap();
            std::fs::write(dist_dir.join("assets/doc.pdf"), b"%PDF-1.4").unwrap();
            std::fs::write(dist_dir.join("assets/v.webm"), b"webm").unwrap();
            std::fs::write(dist_dir.join("assets/v.mp4"), b"mp4").unwrap();

            let build_manifest_text = build_manifest_for_dir("media-ui", &dist_dir, None, None);
            let bm_json: J = serde_json::from_str(&build_manifest_text).unwrap();
            let dist_digest = bm_json["dist_digest"].as_str().unwrap().to_string();
            let dist_hex = dist_digest.strip_prefix("sha256:").unwrap().to_string();
            std::fs::write(plugin_dir.join("web-build.json"), build_manifest_text).unwrap();

            std::fs::write(
                plugin_dir.join("init.lua"),
                r#"
return {
  name = "media-ui",
  web = {
    dir = "dist",
    fallback = "index.html",
    build_manifest = "web-build.json",
    panels = {
      {
        panel_id = "overview",
        title = "Media Overview",
        slot = "sidebar",
        entry = "panels/overview.html",
      },
    },
  },
  apply = function() end,
}
"#,
            )
            .unwrap();

            let token = "test-web-http-parity-token-0123456789";
            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": token,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = Rc::new(std::cell::RefCell::new(Some(rt.session_id.clone())));

            // Reserved /_mare namespace must reject dynamic routes and asset prefixes
            let bad_route = manager.web().register_route(
                "GET",
                "/_mare/assets/v1/hijack",
                rt.host.instance_id,
                sid.clone(),
                None,
                Rc::new(|_| {
                    Box::pin(async {
                        Ok(mare_host::WebRouteResponse {
                            status: 200,
                            headers: Default::default(),
                            body: "hijack".into(),
                        })
                    })
                }),
            );
            assert!(bad_route.is_err(), "register_route must reject /_mare/*");
            let bad_prefix = manager.web().register_assets(mare_host::web_registry::RegisterAssetsArgs {
                prefix: "/_mare/assets",
                dir: &dist_dir,
                root_guard: None,
                index: None,
                fallback: None,
                host_id: rt.host.instance_id,
                owner_session_id: sid.clone(),
                plugin: None,
                declarative: false,
            });
            assert!(bad_prefix.is_err(), "register_assets must reject /_mare/*");

            // Even if a root mount `/` with fallback exists, /_mare/assets/v1/missing must never hit fallback
            let _root_mount = manager
                .web()
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/",
                    dir: &dist_dir,
                    root_guard: None,
                    index: Some("index.html"),
                    fallback: Some("index.html"),
                    host_id: rt.host.instance_id,
                    owner_session_id: sid,
                    plugin: None,
                    declarative: false,
                })
                .unwrap();

            let rpc = RpcRuntime::new(manager.clone(), opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;

            // 1. All 7 new MIME types + nosniff + immutable under /_mare/assets/v1/<dist-hex>/
            for (rel, expected_mime) in [
                ("assets/f.woff2", "font/woff2"),
                ("assets/f.woff", "font/woff"),
                ("assets/f.ttf", "font/ttf"),
                ("assets/f.otf", "font/otf"),
                ("assets/doc.pdf", "application/pdf"),
                ("assets/v.webm", "video/webm"),
                ("assets/v.mp4", "video/mp4"),
            ] {
                let path = format!("/_mare/assets/v1/{dist_hex}/{rel}");
                let res = raw_http(
                    addr,
                    &format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
                )
                .await;
                let (head, _) = split_http_head_body(&res);
                assert!(head.starts_with("HTTP/1.1 200"), "{path}: {head}");
                assert_eq!(header_value(&head, "content-type").as_deref(), Some(expected_mime), "{path}");
                assert_eq!(header_value(&head, "x-content-type-options").as_deref(), Some("nosniff"));
                assert_eq!(
                    header_value(&head, "cache-control").as_deref(),
                    Some("private, max-age=31536000, immutable")
                );
                assert_eq!(header_value(&head, "mare-dist-digest").as_deref(), Some(dist_digest.as_str()));
            }

            // 2. HTML / panel entry under /_mare/assets/v1/<dist-hex>/ MUST send Cache-Control: no-store
            let panel_immut = raw_http(
                addr,
                &format!(
                    "GET /_mare/assets/v1/{dist_hex}/panels/overview.html HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            let (panel_head, _) = split_http_head_body(&panel_immut);
            assert!(panel_head.starts_with("HTTP/1.1 200"), "{panel_head}");
            assert_eq!(header_value(&panel_head, "cache-control").as_deref(), Some("no-store"));

            // 3. Mutable non-HTML URL (even with hash-like filename and ?v=1) sends private, no-cache
            let mut_js = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js?v=1 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            let (mut_head, mut_body) = split_http_head_body(&mut_js);
            assert!(mut_head.starts_with("HTTP/1.1 200"), "{mut_head}");
            assert_eq!(header_value(&mut_head, "cache-control").as_deref(), Some("private, no-cache"));
            assert_eq!(mut_body, "console.log(1);");
            let js_etag = header_value(&mut_head, "etag").expect("ETag present");
            assert!(js_etag.starts_with("\"sha256-") && js_etag.ends_with('"'), "{js_etag}");

            // 4. HEAD exact parity with GET
            let head_js = raw_http(
                addr,
                &format!(
                    "HEAD /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            let (head_head, head_body) = split_http_head_body(&head_js);
            assert!(head_head.starts_with("HTTP/1.1 200"), "{head_head}");
            assert!(head_body.is_empty(), "HEAD body must be empty");
            assert_eq!(header_value(&head_head, "etag").as_deref(), Some(js_etag.as_str()));
            assert_eq!(header_value(&head_head, "content-type"), header_value(&mut_head, "content-type"));
            assert_eq!(header_value(&head_head, "content-length"), header_value(&mut_head, "content-length"));
            assert_eq!(header_value(&head_head, "cache-control"), header_value(&mut_head, "cache-control"));
            assert_eq!(header_value(&head_head, "mare-dist-digest"), header_value(&mut_head, "mare-dist-digest"));

            // 5. Post-auth If-None-Match -> 304; unauthenticated If-None-Match -> 401 (NEVER 304!)
            let cond_hit = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nIf-None-Match: {js_etag}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            let (cond_head, cond_body) = split_http_head_body(&cond_hit);
            assert!(cond_head.starts_with("HTTP/1.1 304"), "{cond_head}");
            assert!(cond_body.is_empty(), "304 must have empty body");
            assert_eq!(header_value(&cond_head, "etag").as_deref(), Some(js_etag.as_str()));
            assert_eq!(header_value(&cond_head, "cache-control").as_deref(), Some("private, no-cache"));

            // HEAD with matching ETag -> 304; RFC 9110 weak comparison matches W/ with same opaque tag (-> 304),
            // wildcard `*` (-> 304), quote-aware multi-tag lists, while lowercase `w/` or mismatched tags return 200.
            let head_cond = raw_http(
                addr,
                &format!(
                    "HEAD /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nIf-None-Match: {js_etag}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(head_cond.starts_with("HTTP/1.1 304"), "{head_cond}");

            let weak_etag_req = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nIf-None-Match: W/{js_etag}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            let (weak_head, weak_body) = split_http_head_body(&weak_etag_req);
            assert!(weak_head.starts_with("HTTP/1.1 304"), "RFC 9110 weak comparison must return 304: {weak_head}");
            assert!(weak_body.is_empty(), "304 must have empty body");

            let wildcard_etag_req = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nIf-None-Match: *\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(wildcard_etag_req.starts_with("HTTP/1.1 304"), "wildcard If-None-Match must 304: {wildcard_etag_req}");

            let quoted_comma_miss = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nIf-None-Match: \"a,b\"\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(quoted_comma_miss.starts_with("HTTP/1.1 200"), "{quoted_comma_miss}");

            let quoted_comma_multi_hit = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nIf-None-Match: \"a,b\", {js_etag}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(quoted_comma_multi_hit.starts_with("HTTP/1.1 304"), "{quoted_comma_multi_hit}");

            let multi_weak_req = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nIf-None-Match: \"other-tag\", W/{js_etag}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(multi_weak_req.starts_with("HTTP/1.1 304"), "{multi_weak_req}");

            let lowercase_weak_req = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nIf-None-Match: w/{js_etag}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            let (lc_head, lc_body) = split_http_head_body(&lowercase_weak_req);
            assert!(lc_head.starts_with("HTTP/1.1 200"), "lowercase w/ is invalid per RFC 9110: {lc_head}");
            assert_eq!(lc_body, "console.log(1);");

            let unauth_weak = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nIf-None-Match: W/{js_etag}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(unauth_weak.starts_with("HTTP/1.1 401"), "auth must precede weak If-None-Match: {unauth_weak}");

            let mismatch_etag_req = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nIf-None-Match: \"sha256-0000\"\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(mismatch_etag_req.starts_with("HTTP/1.1 200"), "{mismatch_etag_req}");

            // Invalid decoded paths on mutable prefix (`.`, `//`, `:`, control char) return 400.
            for bad_asset_path in [
                "/plugins/media-ui/./index.html",
                "/plugins/media-ui/assets//app.12345.js",
                "/plugins/media-ui/foo:bar",
                "/plugins/media-ui/foo%0abar",
            ] {
                let bad_resp = raw_http(
                    addr,
                    &format!(
                        "GET {bad_asset_path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                    ),
                )
                .await;
                assert!(bad_resp.starts_with("HTTP/1.1 400"), "{bad_asset_path}: {bad_resp}");
            }

            let unauth_cond = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nIf-None-Match: {js_etag}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(
                unauth_cond.starts_with("HTTP/1.1 401"),
                "unauthenticated If-None-Match must 401, not 304: {unauth_cond}"
            );

            // 6. SPA fallback HTML & 303 auth redirect MUST send Cache-Control: no-store
            let spa_fb = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/dashboard/tab HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            let (spa_head, spa_body) = split_http_head_body(&spa_fb);
            assert!(spa_head.starts_with("HTTP/1.1 200"), "{spa_head}");
            assert_eq!(spa_body, "<html>fallback</html>");
            assert_eq!(header_value(&spa_head, "cache-control").as_deref(), Some("no-store"));

            let redir_303 = raw_http(
                addr,
                &format!("GET /plugins/media-ui/index.html?token={token} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            let (r303_head, _) = split_http_head_body(&redir_303);
            assert!(r303_head.starts_with("HTTP/1.1 303"), "{r303_head}");
            assert_eq!(header_value(&r303_head, "cache-control").as_deref(), Some("no-store"));

            // 7. Missing path under /_mare/assets/v1/ never falls back to `/` SPA fallback
            let missing_immut = raw_http(
                addr,
                &format!(
                    "GET /_mare/assets/v1/{dist_hex}/missing HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(missing_immut.starts_with("HTTP/1.1 404"), "{missing_immut}");

            // 7b. `is_panel_entry` 200 OK & 304 Not Modified emit sandbox CSP + `X-Frame-Options: SAMEORIGIN`.
            let panel_200 = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/panels/overview.html HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            let (p200_head, _) = split_http_head_body(&panel_200);
            assert!(p200_head.starts_with("HTTP/1.1 200"), "{p200_head}");
            assert_eq!(
                header_value(&p200_head, "content-security-policy").as_deref(),
                Some("sandbox allow-scripts; frame-ancestors 'self'")
            );
            assert_eq!(header_value(&p200_head, "x-frame-options").as_deref(), Some("SAMEORIGIN"));
            let panel_etag = header_value(&p200_head, "etag").expect("panel etag");

            let panel_304 = raw_http(
                addr,
                &format!(
                    "GET /plugins/media-ui/panels/overview.html HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nIf-None-Match: {panel_etag}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            let (p304_head, _) = split_http_head_body(&panel_304);
            assert!(p304_head.starts_with("HTTP/1.1 304"), "{p304_head}");
            assert_eq!(
                header_value(&p304_head, "content-security-policy").as_deref(),
                Some("sandbox allow-scripts; frame-ancestors 'self'")
            );
            assert_eq!(header_value(&p304_head, "x-frame-options").as_deref(), Some("SAMEORIGIN"));

            // 8. Non-loopback plain HTTP and TLS both allow panel entries (with CSP sandbox headers)
            let remote_bind: SocketAddr = "192.0.2.10:8443".parse().unwrap();
            let remote_peer: SocketAddr = "192.0.2.99:54321".parse().unwrap();

            let plain_panel_req = format!(
                "GET /plugins/media-ui/panels/overview.html HTTP/1.1\r\nHost: {remote_bind}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            );
            let plain_panel_resp = duplex_http_request(
                rpc.clone(),
                token,
                remote_bind,
                remote_peer,
                false,
                false,
                &plain_panel_req,
            )
            .await;
            assert!(
                plain_panel_resp.starts_with("HTTP/1.1 200"),
                "plain-HTTP non-loopback listener must allow panel entry: {plain_panel_resp}"
            );

            let plain_immut_panel_req = format!(
                "GET /_mare/assets/v1/{dist_hex}/panels/overview.html HTTP/1.1\r\nHost: {remote_bind}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            );
            let plain_immut_panel_resp = duplex_http_request(
                rpc.clone(),
                token,
                remote_bind,
                remote_peer,
                false,
                false,
                &plain_immut_panel_req,
            )
            .await;
            assert!(
                plain_immut_panel_resp.starts_with("HTTP/1.1 200"),
                "plain-HTTP non-loopback listener must allow immutable panel entry URL too: {plain_immut_panel_resp}"
            );

            let tls_panel_resp = duplex_http_request(
                rpc.clone(),
                token,
                remote_bind,
                remote_peer,
                false,
                true,
                &plain_panel_req,
            )
            .await;
            assert!(
                tls_panel_resp.starts_with("HTTP/1.1 200"),
                "non-loopback TLS listener must allow panel entry: {tls_panel_resp}"
            );

            // 9. Mid-read reload/eviction guard via `before_next_asset_read` on immutable `/_mare/assets/v1/`:
            //    if asset_epoch / dist_digest changes while resolve is in flight, return 404 (never stale bytes).
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            crate::web::before_next_asset_read(move || {
                let _ = entered_tx.send(());
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            let immut_race_req = format!(
                "GET /_mare/assets/v1/{dist_hex}/assets/app.12345.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            );
            let race_fut = tokio::task::spawn_local(async move { raw_http(addr, &immut_race_req).await });
            tokio::time::timeout(Duration::from_secs(3), entered_rx).await.unwrap().unwrap();
            // Evict the old dist_digest by changing index.html + rewriting web-build.json and syncing plugins again.
            std::fs::write(dist_dir.join("index.html"), "<html>reloaded</html>").unwrap();
            let updated_manifest = build_manifest_for_dir("media-ui", &dist_dir, None, None);
            std::fs::write(plugin_dir.join("web-build.json"), updated_manifest).unwrap();
            rt.host.sync_web_assets();
            release_tx.send(()).unwrap();
            let raced_immut = tokio::time::timeout(Duration::from_secs(3), race_fut).await.unwrap().unwrap();
            assert!(
                raced_immut.starts_with("HTTP/1.1 404"),
                "mid-read epoch/digest eviction must return 404, got: {raced_immut}"
            );

            tokio::time::timeout(Duration::from_secs(3), srv.shutdown()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all()).await.unwrap();
            drop(guard);
        })
        .await;
}

async fn read_reply_collecting_notifs(
    cr: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    id: u64,
) -> (J, Vec<J>) {
    let mut notifs = Vec::new();
    loop {
        let msg =
            tokio::time::timeout(Duration::from_secs(5), rpc_read(cr)).await.expect("timed out waiting for RPC reply");
        if msg.get("id").and_then(J::as_u64) == Some(id) {
            return (msg, notifs);
        }
        notifs.push(msg);
    }
}

async fn next_notification(cr: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>, method: &str) -> J {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let msg = rpc_read(cr).await;
            if msg.get("method").and_then(J::as_str) == Some(method) {
                return msg;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for notification `{method}`"))
}

#[tokio::test]
async fn runtime_register_panel_lifecycle_disposer_cleanup_and_conflict() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, _sid) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
            }))
            .await;

            let asset_dir = _dir.path().join("rt-panel-assets");
            std::fs::create_dir_all(&asset_dir).unwrap();
            std::fs::write(asset_dir.join("index.html"), "<html>shell</html>").unwrap();
            std::fs::write(asset_dir.join("panel.html"), "<html>panel</html>").unwrap();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} }
                }),
            )
            .await;
            let (init_r, init_notifs) = read_reply_collecting_notifs(&mut cr, 1).await;
            assert!(init_r["error"].is_null(), "{init_r}");
            assert!(
                !init_notifs.iter().any(|n| n["method"].as_str().is_some_and(|m| m.starts_with("webserver/"))),
                "no spurious webserver/* notifications may fire before/during initialize: {init_notifs:?}"
            );

            // Register runtime assets, emitting `webserver/assets-changed`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "webserver.register_assets",
                    "params": { "dir": asset_dir, "prefix": "/rt-panels" }
                }),
            )
            .await;
            let (r_assets, n_assets) = read_reply_collecting_notifs(&mut cr, 2).await;
            assert!(r_assets["error"].is_null(), "{r_assets}");
            let assets_notif = match n_assets.iter().find(|m| m["method"] == "webserver/assets-changed").cloned() {
                Some(m) => m,
                None => next_notification(&mut cr, "webserver/assets-changed").await,
            };
            assert_eq!(assets_notif["params"]["prefix"], "/rt-panels");

            // Register runtime panel, emitting `webserver/panels-changed`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "webserver.register_panel",
                    "params": {
                        "panel_id": "inspector",
                        "title": "Runtime Inspector",
                        "slot": "sidebar",
                        "entry": "panel.html",
                        "scope": "host",
                        "order": 15
                    }
                }),
            )
            .await;
            let (r_panel, n_panels) = read_reply_collecting_notifs(&mut cr, 3).await;
            let reg_id = r_panel["result"]["registration_id"].as_str().expect("registration_id").to_string();
            let panel_added_notif = match n_panels.iter().find(|m| m["method"] == "webserver/panels-changed").cloned() {
                Some(m) => m,
                None => next_notification(&mut cr, "webserver/panels-changed").await,
            };
            assert_eq!(panel_added_notif["params"]["reason"], "panel_registered");

            // Duplicate registration for same key fails with `webserver.panel_conflict`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "webserver.register_panel",
                    "params": {
                        "panel_id": "inspector",
                        "title": "Duplicate",
                        "slot": "sidebar",
                        "entry": "panel.html"
                    }
                }),
            )
            .await;
            let (r_dup, _) = read_reply_collecting_notifs(&mut cr, 4).await;
            assert_eq!(r_dup["error"]["data"]["code"], "webserver.panel_conflict", "{r_dup}");

            // `webserver.list_panels` returns the registered panel with resolved `entry_url` & `ready: true`.
            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": 5, "method": "webserver.list_panels", "params": {} }))
                .await;
            let (r_list, _) = read_reply_collecting_notifs(&mut cr, 5).await;
            let list = r_list["result"]["data"].as_array().unwrap();
            assert_eq!(list.len(), 1, "{r_list}");
            assert_eq!(list[0]["panel_id"], "inspector");
            assert_eq!(list[0]["entry_url"], "/rt-panels/panel.html");
            assert_eq!(list[0]["scope"], "host");
            assert_eq!(list[0]["ready"], true);

            // Releasing registration via `registrations.release` removes the panel and emits `webserver/panels-changed`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": "registrations.release",
                    "params": { "registration_id": reg_id }
                }),
            )
            .await;
            let (r_rel, n_rel) = read_reply_collecting_notifs(&mut cr, 6).await;
            assert!(r_rel["error"].is_null(), "{r_rel}");
            let panel_removed_notif = match n_rel.iter().find(|m| m["method"] == "webserver/panels-changed").cloned() {
                Some(m) => m,
                None => next_notification(&mut cr, "webserver/panels-changed").await,
            };
            assert_eq!(panel_removed_notif["params"]["reason"], "panel_removed");

            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": 7, "method": "webserver.list_panels", "params": {} }))
                .await;
            let (r_empty, _) = read_reply_collecting_notifs(&mut cr, 7).await;
            assert_eq!(r_empty["result"]["data"].as_array().unwrap().len(), 0);

            // Re-register and drop connection: disconnecting owner releases the panel cleanly on host.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 8,
                    "method": "webserver.register_panel",
                    "params": {
                        "panel_id": "ephemeral",
                        "title": "Ephemeral",
                        "slot": "main",
                        "entry": "panel.html"
                    }
                }),
            )
            .await;
            let (r_ephem, _) = read_reply_collecting_notifs(&mut cr, 8).await;
            assert!(r_ephem["error"].is_null(), "{r_ephem}");
            assert_eq!(rpc.manager.web().list_panels(None).len(), 1);

            drop(cw);
            drop(cr);
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
            assert_eq!(rpc.manager.web().list_panels(None).len(), 0);

            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn cordis_requires_services_and_notifications_and_initialize_provenance() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let work = dir.path();

            // Shell web-ui mount at `/` with `web-build.json` (checked by `initialize.server`).
            let shell_dir = work.join(".mare/plugins/web-ui");
            let shell_dist = shell_dir.join("dist");
            std::fs::create_dir_all(&shell_dist).unwrap();
            let shell_idx = b"<html>shell-ui</html>";
            std::fs::write(shell_dist.join("index.html"), shell_idx).unwrap();
            std::fs::write(shell_dir.join("web-build.json"), build_manifest_for_dir("web-ui", &shell_dist, None, None))
                .unwrap();
            std::fs::write(
                shell_dir.join("mare-plugin.toml"),
                "name = \"web-ui\"\n[web]\ndir = \"dist\"\nprefix = \"/\"\nbuild_manifest = \"web-build.json\"\n",
            )
            .unwrap();
            std::fs::write(shell_dir.join("init.lua"), "return { name = 'web-ui' }\n").unwrap();

            // Consumer plugin declaring panel gated on custom Cordis service `telemetry`.
            let panel_dir = work.join(".mare/plugins/telemetry-panel");
            let panel_dist = panel_dir.join("dist/panels");
            std::fs::create_dir_all(&panel_dist).unwrap();
            std::fs::write(panel_dir.join("dist/index.html"), "<html>idx</html>").unwrap();
            std::fs::write(panel_dist.join("live.html"), "<html>live</html>").unwrap();
            std::fs::write(
                panel_dir.join("web-build.json"),
                build_manifest_for_dir("telemetry-panel", &panel_dir.join("dist"), None, None),
            )
            .unwrap();
            std::fs::write(
                panel_dir.join("mare-plugin.toml"),
                r#"
name = "telemetry-panel"
[web]
dir = "dist"
build_manifest = "web-build.json"
[[web.panels]]
panel_id = "telemetry"
title = "Telemetry"
slot = "sidebar"
entry = "panels/live.html"
scope = "session"
requires_services = [{ service = "telemetry", methods = ["read"] }]
order = 1
"#,
            )
            .unwrap();
            std::fs::write(panel_dir.join("init.lua"), "return { name = 'telemetry-panel' }\n").unwrap();

            // Provider plugin capable of dynamically providing and withdrawing the `telemetry` Cordis service.
            let prov_dir = work.join(".mare/plugins/telemetry-prov");
            std::fs::create_dir_all(&prov_dir).unwrap();
            std::fs::write(
                prov_dir.join("init.lua"),
                r#"
return {
    name = "telemetry-prov",
    provide = { "telemetry" },
    contracts = {
        telemetry = {
            methods = {
                read = {
                    doc = "read telemetry",
                    expose = "both",
                    params = { type = "object", properties = {}, additionalProperties = false },
                    order = {},
                    result = { type = "boolean" },
                },
            },
        },
    },
    events = {
        ["test/telemetry-provide"] = { doc = "provide telemetry", mode = "emit", expose = "process" },
        ["test/telemetry-withdraw"] = { doc = "withdraw telemetry", mode = "emit", expose = "process" },
    },
    apply = function(ctx)
        local cordis = require("cordis")
        local lib = require("mare_lib")
        local fiber
        ctx:on("test/telemetry-provide", function()
            if not fiber then
                fiber = ctx:plugin({
                    name = "telemetry-child",
                    apply = function(sub_ctx)
                        lib.service(sub_ctx, "telemetry", {
                            read = function() return true end,
                        })
                    end,
                })
                cordis.await(fiber)
            end
        end)
        ctx:on("test/telemetry-withdraw", function()
            if fiber then
                local done = fiber:dispose()
                if done then
                    done:await()
                end
                fiber = nil
            end
        end)
    end,
}
"#,
            )
            .unwrap();

            let cfg = json!({
                "model": "faux/echo",
                "plugins": {
                    "permissions": { "enabled": false }
                }
            });
            let opts = HostOptions {
                cwd: work.to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: cfg,
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid1 = rt.session_id.clone();
            assert!(rt.host.kernel.problems().is_empty(), "problems: {:?}", rt.host.kernel.problems());
            let rpc = RpcRuntime::new(manager.clone(), opts.clone(), rt.host.clone(), Some(sid1.clone()), false);

            // Owner connection (`Principal::Owner`).
            let (c1, s1) = tokio::io::duplex(131072);
            let (sr1, sw1) = tokio::io::split(s1);
            let (cr1, mut cw1) = tokio::io::split(c1);
            let mut cr1 = BufReader::new(cr1);
            let t1 = tokio::task::spawn_local(serve_manager(rpc.clone(), sr1, sw1, true, None, std::future::pending()));

            rpc_send(
                &mut cw1,
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } }),
            )
            .await;
            let (init_r, _) = read_reply_collecting_notifs(&mut cr1, 1).await;
            assert!(rt.host.kernel.service_has_capability("webserver", "panel"));
            assert!(
                rt.host
                    .kernel
                    .check_service_requirement_for_rpc("webserver", &["list_panels".into()], &["panel".into()])
                    .is_ok()
            );
            let shell_digest = manager.web().server_asset_info().unwrap().dist_digest.unwrap();
            assert_eq!(init_r["result"]["server"]["dist_digest"], shell_digest, "{init_r}");
            assert_eq!(init_r["result"]["server"]["local"], true, "{init_r}");

            // Initially `telemetry` Cordis service is absent -> ready: false.
            rpc_send(&mut cw1, json!({ "jsonrpc": "2.0", "id": 2, "method": "webserver.list_panels", "params": {} })).await;
            let (r2, _) = read_reply_collecting_notifs(&mut cr1, 2).await;
            let p2 = &r2["result"]["data"][0];
            assert_eq!(p2["ready"], false, "{p2}");
            assert!(
                p2["unavailable_reason"].as_str().unwrap_or_default().contains("missing required service 'telemetry'"),
                "{p2}"
            );

            // Unknown session_id returns `unknown_session`.
            rpc_send(
                &mut cw1,
                json!({ "jsonrpc": "2.0", "id": 3, "method": "webserver.list_panels", "params": { "session_id": "nonexistent-sid" } }),
            )
            .await;
            let (r3, _) = read_reply_collecting_notifs(&mut cr1, 3).await;
            assert_eq!(r3["error"]["data"]["code"], "unknown_session", "{r3}");

            // Dynamically register live Cordis service `telemetry` on session kernel -> fires `webserver/panels-changed`.
            let _ = rt.host.kernel.emit("test/telemetry-provide", mlua::MultiValue::new()).await;
            assert!(
                rt.host.kernel.service("telemetry").is_some(),
                "telemetry service must be live after emit; problems: {:?}",
                rt.host.kernel.problems()
            );

            let svc_notif = next_notification(&mut cr1, "webserver/panels-changed").await;
            assert_eq!(svc_notif["params"]["reason"], "services_changed");
            assert_eq!(svc_notif["params"]["session_id"], sid1);

            rpc_send(
                &mut cw1,
                json!({ "jsonrpc": "2.0", "id": 4, "method": "webserver.list_panels", "params": { "session_id": sid1 } }),
            )
            .await;
            let (r4, _) = read_reply_collecting_notifs(&mut cr1, 4).await;
            assert_eq!(r4["result"]["data"][0]["ready"], true, "{r4}");

            // Connect a second owner connection -> also sees `ready: true`.
            let (c2, s2) = tokio::io::duplex(131072);
            let (sr2, sw2) = tokio::io::split(s2);
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            let t2 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                super::Principal::Owner,
                true,
                None,
                std::future::pending(),
            ));
            rpc_send(
                &mut cw2,
                json!({ "jsonrpc": "2.0", "id": 10, "method": "initialize", "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} } }),
            )
            .await;
            let _ = read_reply_collecting_notifs(&mut cr2, 10).await;
            rpc_send(&mut cw2, json!({ "jsonrpc": "2.0", "id": 11, "method": "webserver.list_panels", "params": {} })).await;
            let (r11, _) = read_reply_collecting_notifs(&mut cr2, 11).await;
            assert_eq!(r11["result"]["data"][0]["ready"], true, "{r11}");

            // Create and switch active anchor to Session 2 (lacks `telemetry` service) -> emits `webserver/panels-changed` with `session_switched`.
            let rt2 = manager.create_session(opts.clone()).await.unwrap();
            let sid2 = rt2.session_id.clone();
            *rpc.anchor_session_id.borrow_mut() = Some(sid2.clone());
            rpc.wake_events();
            let switch_notif = next_notification(&mut cr1, "webserver/panels-changed").await;
            assert_eq!(switch_notif["params"]["reason"], "session_switched");
            assert_eq!(switch_notif["params"]["session_id"], sid2);

            // Switch back to Session 1 and withdraw `telemetry` service -> emits `services_changed` and reverts `ready: false`.
            *rpc.anchor_session_id.borrow_mut() = Some(sid1.clone());
            rpc.wake_events();
            let switch_back = next_notification(&mut cr1, "webserver/panels-changed").await;
            assert_eq!(switch_back["params"]["session_id"], sid1);

            let _ = rt.host.kernel.emit("test/telemetry-withdraw", mlua::MultiValue::new()).await;
            let withdraw_notif = next_notification(&mut cr1, "webserver/panels-changed").await;
            assert_eq!(withdraw_notif["params"]["reason"], "services_changed");
            let rev_after_withdraw = withdraw_notif["params"]["revision"].as_u64().unwrap();

            // Subsequent runtime panel registration after readiness/session-switch transitions must
            // advance `revision` strictly monotonically (`> rev_after_withdraw`, never duplicate/regress).
            rpc_send(
                &mut cw1,
                json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "webserver.register_assets",
                    "params": { "dir": panel_dir.join("dist"), "prefix": "/mono-rt" }
                }),
            )
            .await;
            let _ = read_reply_collecting_notifs(&mut cr1, 12).await;
            rpc_send(
                &mut cw1,
                json!({
                    "jsonrpc": "2.0",
                    "id": 13,
                    "method": "webserver.register_panel",
                    "params": {
                        "panel_id": "mono_panel",
                        "title": "Mono",
                        "slot": "sidebar",
                        "entry": "panels/live.html"
                    }
                }),
            )
            .await;
            let (r13, n13) = read_reply_collecting_notifs(&mut cr1, 13).await;
            assert!(r13["error"].is_null(), "{r13}");
            let mono_notif = match n13.iter().find(|m| m["method"] == "webserver/panels-changed").cloned() {
                Some(m) => m,
                None => next_notification(&mut cr1, "webserver/panels-changed").await,
            };
            let rev_after_register = mono_notif["params"]["revision"].as_u64().unwrap();
            assert!(
                rev_after_register > rev_after_withdraw,
                "panel change revision must remain strictly monotonic across readiness and registry mutations: {rev_after_register} vs {rev_after_withdraw}"
            );

            // Touch asset manifest and re-sync declarative assets -> emits `webserver/assets-changed`.
            std::fs::write(panel_dist.join("live.html"), "<html>live-v2</html>").unwrap();
            std::fs::write(
                panel_dir.join("web-build.json"),
                build_manifest_for_dir("telemetry-panel", &panel_dir.join("dist"), None, None),
            )
            .unwrap();
            rt.host.sync_web_assets();
            let asset_reload = next_notification(&mut cr1, "webserver/assets-changed").await;
            assert_eq!(asset_reload["params"]["reason"], "reload");

            drop(cw1);
            drop(cw2);
            let _ = tokio::time::timeout(Duration::from_secs(3), t1).await;
            let _ = tokio::time::timeout(Duration::from_secs(3), t2).await;
            tokio::time::timeout(Duration::from_secs(3), manager.shutdown_all()).await.unwrap();
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn panel_classification_flip_mid_read_is_rejected_and_retried_safely() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let work = tempfile::tempdir().unwrap();
            let dist = work.path().join("race-dist");
            std::fs::create_dir_all(&dist).unwrap();
            std::fs::write(dist.join("p.html"), "<html>panel</html>").unwrap();

            let cfg = json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": "toctou-race-token-0123456789abcdef",
                    "accept_partial": ["fs_host_protect"]
                }
            });
            let opts = HostOptions {
                cwd: work.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: cfg,
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager.clone(), opts, rt.host.clone(), Some(sid.clone()), false);
            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;
            let token = "toctou-race-token-0123456789abcdef";

            manager
                .web()
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/plugins/race",
                    dir: &dist,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: rt.host.instance_id,
                    owner_session_id: Rc::new(RefCell::new(Some(sid))),
                    plugin: Some("race".into()),
                    declarative: false,
                })
                .unwrap();

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            crate::web::before_next_asset_read(move || {
                let _ = entered_tx.send(());
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            let req = format!(
                "GET /plugins/race/p.html HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            );
            let req_clone = req.clone();
            let race_fut = tokio::task::spawn_local(async move { raw_http(addr, &req_clone).await });
            tokio::time::timeout(Duration::from_secs(3), entered_rx).await.unwrap().unwrap();

            // Register `p.html` as a runtime panel while the non-panel file read is in flight!
            manager
                .web()
                .register_panel(
                    rt.host.instance_id,
                    Some(&rt.host.kernel),
                    "race",
                    mare_shared::web_panel::PanelSpecV1 {
                        panel_id: "race_panel".into(),
                        title: "Race Panel".into(),
                        icon: None,
                        slot: "sidebar".into(),
                        entry: "p.html".into(),
                        scope: mare_shared::web_panel::PanelScope::Session,
                        requires_services: vec![],
                        order: 1,
                    },
                )
                .unwrap();

            release_tx.send(()).unwrap();
            let raced_resp = tokio::time::timeout(Duration::from_secs(3), race_fut).await.unwrap().unwrap();
            assert!(
                raced_resp.starts_with("HTTP/1.1 404"),
                "classification flip mid-read must abort stale response with 404, got: {raced_resp}"
            );

            // Subsequent request sees the updated `is_panel_entry = true` security headers.
            let fresh_resp = raw_http(addr, &req).await;
            assert!(fresh_resp.starts_with("HTTP/1.1 200"), "{fresh_resp}");
            let lower = fresh_resp.to_ascii_lowercase();
            assert!(
                lower.contains("content-security-policy: sandbox allow-scripts; frame-ancestors 'self'"),
                "expected sandbox CSP header on panel entry: {fresh_resp}"
            );
            assert!(
                lower.contains("x-frame-options: sameorigin"),
                "expected X-Frame-Options: SAMEORIGIN header on panel entry: {fresh_resp}"
            );

            tokio::time::timeout(Duration::from_secs(3), srv.shutdown()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), manager.shutdown_all()).await.unwrap();
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn dynamic_route_rejects_invalid_utf8_body_with_400_and_preserves_valid_utf8() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, _cr, _cw, task, sid) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": "utf8-test-token-0123456789abcdef",
                    "accept_partial": ["fs_host_protect"]
                }
            }))
            .await;

            let cfg = rpc.anchor_host().unwrap().config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;
            let token = "utf8-test-token-0123456789abcdef";

            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let calls_cb = calls.clone();
            let owner = Rc::new(RefCell::new(Some(sid)));
            rpc.manager
                .web()
                .register_route(
                    "POST",
                    "/utf8-echo",
                    1,
                    owner,
                    Some("utf8-test".into()),
                    Rc::new(move |req| {
                        calls_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Box::pin(async move {
                            Ok(mare_host::WebRouteResponse {
                                status: 200,
                                headers: std::collections::BTreeMap::new(),
                                body: req.body,
                            })
                        })
                    }),
                )
                .unwrap();

            // Invalid UTF-8 bytes must be rejected with 400 Bad Request before invoking the handler.
            let mut bad_req = format!(
                "POST /utf8-echo HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: 3\r\nConnection: close\r\n\r\n"
            )
            .into_bytes();
            bad_req.extend_from_slice(&[0xff, 0xfe, 0xfd]);
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(&bad_req).await.unwrap();
            let mut bad_buf = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(3), s.read_to_end(&mut bad_buf)).await;
            let bad_resp = String::from_utf8_lossy(&bad_buf);
            assert!(
                bad_resp.starts_with("HTTP/1.1 400"),
                "invalid UTF-8 dynamic route body must return 400 Bad Request, got: {bad_resp}"
            );
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "handler must not run on invalid UTF-8");

            // Valid multi-byte UTF-8 body is forwarded verbatim.
            let valid_body = "hello 世界 🚀";
            let valid_req = format!(
                "POST /utf8-echo HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{valid_body}",
                valid_body.len()
            );
            let valid_resp = raw_http(addr, &valid_req).await;
            assert!(valid_resp.starts_with("HTTP/1.1 200"), "{valid_resp}");
            let (_, body) = split_http_head_body(&valid_resp);
            assert_eq!(body, valid_body);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

            task.abort();
            let _ = task.await;
            tokio::time::timeout(Duration::from_secs(3), srv.shutdown()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn static_text_assets_negotiate_gzip_preserve_etag_and_skip_binary_and_304() {
    use std::io::Read as _;
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, _cr, _cw, task, sid) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": "gzip-test-token-0123456789abcdef",
                    "accept_partial": ["fs_host_protect"]
                }
            }))
            .await;
            let work = tempfile::tempdir().unwrap();
            let dist = work.path().join("dist");
            std::fs::create_dir_all(&dist).unwrap();
            let large_js = "export const message = '".to_string() + &"a".repeat(2048) + "';\n";
            let tiny_js = "export const x = 1;\n";
            let incomp_body = (1u64..4096)
                .find_map(|seed| {
                    let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
                    let mut s = String::from("//");
                    while s.len() < mare_host::web_assets::GZIP_MIN_BODY_BYTES {
                        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                        let ch = b' ' + ((rng >> 32) % 95) as u8;
                        s.push(ch as char);
                    }
                    mare_host::web_assets::compress_gzip_if_smaller(s.as_bytes()).is_none().then_some(s)
                })
                .expect("deterministic 256B incompressible JS fixture");
            assert!(incomp_body.len() >= mare_host::web_assets::GZIP_MIN_BODY_BYTES);
            let binary_png = [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a].repeat(128);
            std::fs::write(dist.join("app.js"), large_js.as_bytes()).unwrap();
            std::fs::write(dist.join("tiny.js"), tiny_js.as_bytes()).unwrap();
            std::fs::write(dist.join("incomp.js"), incomp_body.as_bytes()).unwrap();
            std::fs::write(dist.join("logo.png"), &binary_png).unwrap();

            let cfg = rpc.anchor_host().unwrap().config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;
            let token = "gzip-test-token-0123456789abcdef";

            rpc.manager
                .web()
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/ui",
                    dir: &dist,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: rpc.anchor_host().unwrap().instance_id,
                    owner_session_id: Rc::new(RefCell::new(Some(sid))),
                    plugin: Some("web-ui".into()),
                    declarative: false,
                })
                .unwrap();

            // Raw TCP helper returning exact head + raw bytes.
            let raw_bytes = |req: String| async move {
                let mut s = TcpStream::connect(addr).await.unwrap();
                s.write_all(req.as_bytes()).await.unwrap();
                let mut buf = Vec::new();
                let _ = tokio::time::timeout(Duration::from_secs(3), s.read_to_end(&mut buf)).await;
                let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                let head = String::from_utf8_lossy(&buf[..split]).to_string();
                (head, buf[split + 4..].to_vec())
            };

            // 1. `Accept-Encoding: br, gzip` compresses compressible JS >= 256B with Vary: Accept-Encoding.
            let (gz_head, gz_body) = raw_bytes(format!(
                "GET /ui/app.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: br, gzip\r\nConnection: close\r\n\r\n"
            ))
            .await;
            assert!(gz_head.starts_with("HTTP/1.1 200"), "{gz_head}");
            assert_eq!(header_value(&gz_head, "content-encoding").as_deref(), Some("gzip"), "{gz_head}");
            assert!(
                header_value(&gz_head, "vary").is_some_and(|v| v.to_ascii_lowercase().contains("accept-encoding")),
                "missing Vary: Accept-Encoding: {gz_head}"
            );
            assert!(gz_body.len() < large_js.len(), "compressed body must be smaller than raw");
            let mut decoded = String::new();
            flate2::read::GzDecoder::new(gz_body.as_slice()).read_to_string(&mut decoded).unwrap();
            assert_eq!(decoded, large_js);
            let gz_etag = header_value(&gz_head, "etag").expect("ETag on gzip response");

            // 2. Conditional If-None-Match with the gzip ETag returns 304 without Content-Encoding or body,
            //    preserving W/ when weak tag matched, and `HEAD` returns strong ETag + raw Content-Length.
            let (cond_head, cond_body) = raw_bytes(format!(
                "GET /ui/app.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: gzip\r\nIf-None-Match: {gz_etag}\r\nConnection: close\r\n\r\n"
            ))
            .await;
            assert!(cond_head.starts_with("HTTP/1.1 304"), "{cond_head}");
            assert!(cond_body.is_empty());
            assert!(header_value(&cond_head, "content-encoding").is_none(), "{cond_head}");
            assert_eq!(header_value(&cond_head, "etag").as_deref(), Some(gz_etag.as_str()), "{cond_head}");
            assert!(
                header_value(&cond_head, "vary").is_some_and(|v| v.to_ascii_lowercase().contains("accept-encoding")),
                "304 must include Vary: Accept-Encoding: {cond_head}"
            );
            let (head_head, head_body) = raw_bytes(format!(
                "HEAD /ui/app.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n"
            ))
            .await;
            assert!(head_head.starts_with("HTTP/1.1 200"), "{head_head}");
            assert!(head_body.is_empty());
            assert!(header_value(&head_head, "content-encoding").is_none(), "{head_head}");
            assert_eq!(
                header_value(&head_head, "content-length").as_deref(),
                Some(large_js.len().to_string().as_str()),
                "{head_head}"
            );
            assert!(
                header_value(&head_head, "etag").is_some_and(|e| !e.starts_with("W/")),
                "HEAD must emit strong ETag matching uncompressed Content-Length: {head_head}"
            );

            // 3. `Accept-Encoding: gzip;q=0` and invalid `gzip;q=2` serve uncompressed; `gzip;q=1, x-gzip;q=0` serves gzip.
            let (id_head, id_body) = raw_bytes(format!(
                "GET /ui/app.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: gzip;q=0\r\nConnection: close\r\n\r\n"
            ))
            .await;
            assert!(id_head.starts_with("HTTP/1.1 200"), "{id_head}");
            assert!(header_value(&id_head, "content-encoding").is_none(), "{id_head}");
            assert!(header_value(&id_head, "vary").is_some_and(|v| v.to_ascii_lowercase().contains("accept-encoding")));
            assert_eq!(id_body, large_js.as_bytes());

            let (q2_head, q2_body) = raw_bytes(format!(
                "GET /ui/app.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: gzip;q=2\r\nConnection: close\r\n\r\n"
            ))
            .await;
            assert!(q2_head.starts_with("HTTP/1.1 200"), "{q2_head}");
            assert!(header_value(&q2_head, "content-encoding").is_none(), "q>1 must be ignored: {q2_head}");
            assert_eq!(q2_body, large_js.as_bytes());

            let (maxq_head, _) = raw_bytes(format!(
                "GET /ui/app.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: gzip;q=1, x-gzip;q=0\r\nConnection: close\r\n\r\n"
            ))
            .await;
            assert!(maxq_head.starts_with("HTTP/1.1 200"), "{maxq_head}");
            assert_eq!(header_value(&maxq_head, "content-encoding").as_deref(), Some("gzip"), "{maxq_head}");

            // 3b. Incompressible >=256B JS serves identity 200 with strong ETag, and conditional 304 keeps strong ETag.
            let (incomp_head, incomp_res_body) = raw_bytes(format!(
                "GET /ui/incomp.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n"
            ))
            .await;
            assert!(incomp_head.starts_with("HTTP/1.1 200"), "{incomp_head}");
            assert!(header_value(&incomp_head, "content-encoding").is_none(), "{incomp_head}");
            assert_eq!(incomp_res_body, incomp_body.as_bytes());
            let incomp_etag = header_value(&incomp_head, "etag").expect("strong ETag on incompressible JS");
            assert!(!incomp_etag.starts_with("W/"), "identity response must keep strong ETag: {incomp_head}");

            let (incomp_304_head, incomp_304_body) = raw_bytes(format!(
                "GET /ui/incomp.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: gzip\r\nIf-None-Match: {incomp_etag}\r\nConnection: close\r\n\r\n"
            ))
            .await;
            assert!(incomp_304_head.starts_with("HTTP/1.1 304"), "{incomp_304_head}");
            assert!(incomp_304_body.is_empty());
            assert_eq!(
                header_value(&incomp_304_head, "etag").as_deref(),
                Some(incomp_etag.as_str()),
                "304 on incompressible >=256B JS must keep strong ETag matching 200: {incomp_304_head}"
            );

            // 4. Tiny JS (< 256B) and binary PNG are never gzip-encoded.
            let (tiny_head, tiny_body) = raw_bytes(format!(
                "GET /ui/tiny.js HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n"
            ))
            .await;
            assert!(tiny_head.starts_with("HTTP/1.1 200"), "{tiny_head}");
            assert!(header_value(&tiny_head, "content-encoding").is_none(), "{tiny_head}");
            assert_eq!(tiny_body, tiny_js.as_bytes());

            let (png_head, png_body) = raw_bytes(format!(
                "GET /ui/logo.png HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n"
            ))
            .await;
            assert!(png_head.starts_with("HTTP/1.1 200"), "{png_head}");
            assert!(header_value(&png_head, "content-encoding").is_none(), "{png_head}");
            assert_eq!(png_body, binary_png);

            task.abort();
            let _ = task.await;
            tokio::time::timeout(Duration::from_secs(3), srv.shutdown()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn fallback_recovery_page_and_root_redirect_behavior() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, _cr, _cw, task, sid) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": "fallback-test-token-0123456789abcdef",
                    "accept_partial": ["fs_host_protect"]
                }
            }))
            .await;

            let cfg = rpc.anchor_host().unwrap().config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;
            let token = "fallback-test-token-0123456789abcdef";

            // 1. With no UI mount registered, `/` and `/ui/` return the static HTML recovery page (200),
            //    `HEAD /ui/` returns 200 with empty body, while unknown paths like `/missing` still return 404.
            for path in ["/", "/ui", "/ui/"] {
                let resp = raw_http(
                    addr,
                    &format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
                )
                .await;
                let (head, body) = split_http_head_body(&resp);
                assert!(head.starts_with("HTTP/1.1 200"), "expected 200 recovery page at {path}, got: {resp}");
                assert!(head.to_ascii_lowercase().contains("content-type: text/html; charset=utf-8"), "{head}");
                assert!(head.to_ascii_lowercase().contains("cache-control: no-store"), "{head}");
                assert!(body.contains("signalridge/mare-web"), "recovery page must explain how to install mare-web: {body}");
            }
            let head_ui = raw_http(
                addr,
                &format!("HEAD /ui/ HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            let (head_ui_h, head_ui_b) = split_http_head_body(&head_ui);
            assert!(head_ui_h.starts_with("HTTP/1.1 200"), "{head_ui}");
            assert!(head_ui_b.is_empty(), "HEAD /ui/ must have empty body: {head_ui}");

            let missing = raw_http(
                addr,
                &format!("GET /nope HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");

            // 2. Topology 2 (only `/ui` mounted): `/ui/` serves UI and `/` redirects (`303`) to `/ui/`.
            let work = tempfile::tempdir().unwrap();
            let dist = work.path().join("dist");
            std::fs::create_dir_all(&dist).unwrap();
            std::fs::write(dist.join("index.html"), "<html>mounted-ui</html>").unwrap();
            let ui_reg_id = rpc
                .manager
                .web()
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/ui",
                    dir: &dist,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: rpc.anchor_host().unwrap().instance_id,
                    owner_session_id: Rc::new(RefCell::new(Some(sid.clone()))),
                    plugin: Some("web-ui".into()),
                    declarative: false,
                })
                .unwrap();

            let root_redir = raw_http(
                addr,
                &format!("GET / HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(root_redir.starts_with("HTTP/1.1 303"), "expected 303 redirect to /ui/ when /ui is mounted: {root_redir}");
            assert_eq!(header_value(&root_redir, "location").as_deref(), Some("/ui/"), "{root_redir}");

            let ui_ok = raw_http(
                addr,
                &format!("GET /ui/ HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(ui_ok.starts_with("HTTP/1.1 200"), "{ui_ok}");
            assert!(ui_ok.contains("<html>mounted-ui</html>"), "{ui_ok}");

            // 3. Topology 3 (only `/` mounted without fallback): `/ui` & `/ui/` redirect (`303`) to `/`,
            //    and `?token=` exchange on `/ui/?token=...` chains `/ui/?token=...` -> `303 /ui/` -> `303 /` -> `200 /`.
            assert!(rpc.manager.web().unregister_asset(&ui_reg_id));
            let root_dist = work.path().join("root-dist");
            std::fs::create_dir_all(&root_dist).unwrap();
            std::fs::write(root_dist.join("index.html"), "<html>root-only-ui</html>").unwrap();
            let _root_reg_id = rpc
                .manager
                .web()
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/",
                    dir: &root_dist,
                    root_guard: None,
                    index: Some("index.html"),
                    fallback: None,
                    host_id: rpc.anchor_host().unwrap().instance_id,
                    owner_session_id: Rc::new(RefCell::new(Some(sid.clone()))),
                    plugin: Some("custom-root".into()),
                    declarative: false,
                })
                .unwrap();
            for p in ["/ui", "/ui/"] {
                let ui_to_root = raw_http(
                    addr,
                    &format!("GET {p} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
                )
                .await;
                assert!(ui_to_root.starts_with("HTTP/1.1 303"), "{p} must redirect to / when only / mounted: {ui_to_root}");
                assert_eq!(header_value(&ui_to_root, "location").as_deref(), Some("/"), "{ui_to_root}");
                assert!(ui_to_root.to_ascii_lowercase().contains("cache-control: no-store"), "{ui_to_root}");
                assert!(ui_to_root.to_ascii_lowercase().contains("x-content-type-options: nosniff"), "{ui_to_root}");
            }
            let login_ui = raw_http(
                addr,
                &format!("GET /ui/?token={token} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(login_ui.starts_with("HTTP/1.1 303"), "{login_ui}");
            assert_eq!(header_value(&login_ui, "location").as_deref(), Some("/ui/"), "{login_ui}");
            let cookie = header_value(&login_ui, "set-cookie")
                .map(|v| v.split(';').next().unwrap().to_string())
                .expect("Set-Cookie");
            let step_ui = raw_http(
                addr,
                &format!("GET /ui/ HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(step_ui.starts_with("HTTP/1.1 303"), "{step_ui}");
            assert_eq!(header_value(&step_ui, "location").as_deref(), Some("/"), "{step_ui}");
            let step_root = raw_http(
                addr,
                &format!("GET / HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(step_root.starts_with("HTTP/1.1 200"), "{step_root}");
            assert!(step_root.contains("<html>root-only-ui</html>"), "{step_root}");

            // 4. Topology 4 (both `/` and `/ui` mounted): `/ui/` serves `/ui` directly without redirecting to `/`.
            let _ui_reg_id_2 = rpc
                .manager
                .web()
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/ui",
                    dir: &dist,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: rpc.anchor_host().unwrap().instance_id,
                    owner_session_id: Rc::new(RefCell::new(Some(sid))),
                    plugin: Some("web-ui".into()),
                    declarative: false,
                })
                .unwrap();
            let both_ui = raw_http(
                addr,
                &format!("GET /ui/ HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(both_ui.starts_with("HTTP/1.1 200"), "explicit /ui mount must win over /: {both_ui}");
            assert!(both_ui.contains("<html>mounted-ui</html>"), "{both_ui}");
            let both_root = raw_http(
                addr,
                &format!("GET / HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(both_root.starts_with("HTTP/1.1 200"), "{both_root}");
            assert!(both_root.contains("<html>root-only-ui</html>"), "{both_root}");

            task.abort();
            let _ = task.await;
            tokio::time::timeout(Duration::from_secs(3), srv.shutdown()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn list_panels_splits_optional_methods_for_peer_and_notifies_revocation() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let work = dir.path();

            // Plugin declaring mandatory read `snapshot`, optional peer `inspect`, optional primary `control`.
            let plugin_dir = work.join(".mare/plugins/ro-panel");
            let dist_dir = plugin_dir.join("dist/panels");
            std::fs::create_dir_all(&dist_dir).unwrap();
            std::fs::write(plugin_dir.join("dist/index.html"), "<html>idx</html>").unwrap();
            std::fs::write(dist_dir.join("panel.html"), "<html>ro-panel</html>").unwrap();
            std::fs::write(
                plugin_dir.join("mare-plugin.toml"),
                r#"
name = "ro-panel"
[web]
dir = "dist"
build_manifest = "web-build.json"
[[web.panels]]
panel_id = "main"
title = "RO Panel"
slot = "sidebar"
entry = "panels/panel.html"
scope = "session"
requires_services = [{ service = "panel_ops", methods = ["snapshot"], optional_methods = ["inspect", "control"] }]
order = 1
"#,
            )
            .unwrap();
            std::fs::write(
                plugin_dir.join("web-build.json"),
                build_manifest_for_dir("ro-panel", &plugin_dir.join("dist"), None, None),
            )
            .unwrap();
            std::fs::write(
                plugin_dir.join("init.lua"),
                r#"
return {
    name = "ro-panel",
    provide = { "panel_ops" },
    contracts = {
        panel_ops = {
            methods = {
                snapshot = { doc = "read", expose = "both", access = "peer", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object", properties = { ok = { type = "boolean" } } } },
                inspect = { doc = "inspect", expose = "both", access = "peer", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object", properties = { detail = { type = "boolean" } } } },
                control = { doc = "write", expose = "both", access = "primary", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object", properties = { mutated = { type = "boolean" } } } },
            },
        },
    },
    apply = function(ctx)
        require("mare_lib").service(ctx, "panel_ops", {
            snapshot = function() return { ok = true } end,
            inspect = function() return { detail = true } end,
            control = function() return { mutated = true } end,
        })
    end,
}
"#,
            )
            .unwrap();

            let cfg = json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "peer": {
                    "allow": ["webserver.list_panels", "panel_ops.snapshot", "panel_ops.inspect", "panel_ops.control"]
                }
            });
            let opts = HostOptions {
                cwd: work.to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: cfg,
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = rt.session_id.clone();
            assert!(rt.host.kernel.problems().is_empty(), "problems: {:?}", rt.host.kernel.problems());
            let rpc = RpcRuntime::new(manager.clone(), opts, rt.host.clone(), Some(sid.clone()), false);

            // Owner sees full methods (`control`, `inspect`, `snapshot`).
            let (oc, os) = tokio::io::duplex(65536);
            let (osr, osw) = tokio::io::split(os);
            let ot = tokio::task::spawn_local(serve_manager(rpc.clone(), osr, osw, true, None, std::future::pending()));
            let (ocr, mut ocw) = tokio::io::split(oc);
            let mut ocr = BufReader::new(ocr);
            rpc_send(&mut ocw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{}}})).await;
            let _ = read_reply_collecting_notifs(&mut ocr, 1).await;
            rpc_send(&mut ocw, json!({"jsonrpc":"2.0","id":2,"method":"webserver.list_panels","params":{}})).await;
            let (o_panels, _) = read_reply_collecting_notifs(&mut ocr, 2).await;
            let op0 = &o_panels["result"]["data"][0];
            assert_eq!(op0["ready"], true, "{op0}");
            assert_eq!(op0["methods"], json!(["panel_ops.control", "panel_ops.inspect", "panel_ops.snapshot"]), "{op0}");

            // Peer sees ready=true, primary `control` omitted (`["panel_ops.inspect", "panel_ops.snapshot"]`).
            let (pc, ps) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(ps);
            let pt = tokio::task::spawn_local(super::serve::serve_peer_manager(rpc.clone(), psr, psw, None));
            let (pcr, mut pcw) = tokio::io::split(pc);
            let mut pcr = BufReader::new(pcr);
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{}}})).await;
            let _ = read_reply_collecting_notifs(&mut pcr, 1).await;
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":2,"method":"webserver.list_panels","params":{}})).await;
            let (p_panels, _) = read_reply_collecting_notifs(&mut pcr, 2).await;
            let pp0 = &p_panels["result"]["data"][0];
            assert_eq!(pp0["ready"], true, "{pp0}");
            assert_eq!(pp0["methods"], json!(["panel_ops.inspect", "panel_ops.snapshot"]), "{pp0}");

            // Mid-session capability revocation: revoke `panel_ops.inspect` via `options.set` -> peer notified & method disappears.
            rpc_send(
                &mut ocw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "options.set",
                    "params": { "session_id": sid, "values": { "peer": { "allow": ["webserver.list_panels", "panel_ops.snapshot"] } } }
                }),
            )
            .await;
            let (o_set, _) = read_reply_collecting_notifs(&mut ocr, 3).await;
            assert!(o_set["error"].is_null(), "{o_set}");

            let rev_notif = next_notification(&mut pcr, "webserver/panels-changed").await;
            assert_eq!(rev_notif["params"]["reason"], "services_changed");

            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":3,"method":"webserver.list_panels","params":{}})).await;
            let (p_panels2, _) = read_reply_collecting_notifs(&mut pcr, 3).await;
            let pp2 = &p_panels2["result"]["data"][0];
            assert_eq!(pp2["ready"], true, "{pp2}");
            assert_eq!(pp2["methods"], json!(["panel_ops.snapshot"]), "{pp2}");

            // Revoke mandatory `panel_ops.snapshot`: ready flips to false and methods becomes [].
            rpc_send(
                &mut ocw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "options.set",
                    "params": { "session_id": sid, "values": { "peer": { "allow": ["webserver.list_panels"] } } }
                }),
            )
            .await;
            let (o_set2, _) = read_reply_collecting_notifs(&mut ocr, 4).await;
            assert!(o_set2["error"].is_null(), "{o_set2}");
            let _ = next_notification(&mut pcr, "webserver/panels-changed").await;
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":4,"method":"webserver.list_panels","params":{}})).await;
            let (p_panels3, _) = read_reply_collecting_notifs(&mut pcr, 4).await;
            let pp3 = &p_panels3["result"]["data"][0];
            assert_eq!(pp3["ready"], false, "{pp3}");
            assert_eq!(pp3["methods"], json!([]), "{pp3}");
            assert!(pp3["unavailable_reason"].is_string(), "{pp3}");

            drop((pcw, pcr, ocw, ocr));
            let _ = tokio::time::timeout(Duration::from_secs(3), pt).await;
            let _ = tokio::time::timeout(Duration::from_secs(3), ot).await;
            tokio::time::timeout(Duration::from_secs(3), manager.shutdown_all()).await.unwrap();
            drop(guard);
        })
        .await;
}

/// Issue #914 & #915:
/// - #914: HMAC session cookies survive across distinct host `AuthState` instances with the same
///   port + token and invalidate when the token changes.
/// - #915: recovery HTML (`/`) and mounted UI HTML (`/ui/`) emit shell CSP + `X-Frame-Options: SAMEORIGIN`.
#[tokio::test]
async fn persistent_hmac_cookie_survives_restart_and_ui_html_emits_security_headers() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, _cr, _cw, task, sid) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": "restart-persist-token-0123456789abcdef",
                    "accept_partial": ["fs_host_protect"]
                }
            }))
            .await;

            let token_a = "restart-persist-token-0123456789abcdef";
            let token_b = "rotated-token-0123456789abcdef-9999999";

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let one_shot = |rpc: Rc<RpcRuntime>, tok: &'static str| {
                let fut = listener.accept();
                async move {
                    let (stream, peer) = fut.await.unwrap();
                    tokio::task::spawn_local(async move {
                        crate::web::serve_test_http_with_transport(stream, rpc, tok, addr, peer, true, false).await;
                    });
                }
            };

            // 1. Instance 1: login via ?token=... -> obtain persistent HMAC cookie.
            let accept1 = one_shot(Rc::clone(&rpc), token_a);
            let raw1 = format!("GET /ui/?token={token_a} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            let req1 = raw_http(addr, &raw1);
            let ((), login_resp) = tokio::join!(accept1, req1);
            assert!(login_resp.starts_with("HTTP/1.1 303"), "{login_resp}");
            let cookie = header_value(&login_resp, "set-cookie")
                .map(|v| v.split(';').next().unwrap().to_string())
                .expect("Set-Cookie");
            assert!(
                cookie.starts_with(&format!("mare_host_session_{}=", addr.port())),
                "unexpected cookie name: {cookie}"
            );

            // 2. Instance 2 (fresh AuthState, same port + same token): recovery HTML accepts cookie + #915 headers.
            let accept2 = one_shot(Rc::clone(&rpc), token_a);
            let raw2 = format!("GET / HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n");
            let req2 = raw_http(addr, &raw2);
            let ((), rec_resp) = tokio::join!(accept2, req2);
            let (rec_head, _) = split_http_head_body(&rec_resp);
            assert!(rec_head.starts_with("HTTP/1.1 200"), "cookie must survive restart with same token: {rec_resp}");
            let rec_csp = header_value(&rec_resp, "content-security-policy").expect("recovery CSP header");
            assert!(
                rec_csp.contains("default-src 'self'")
                    && rec_csp.contains("script-src 'self'")
                    && rec_csp.contains("frame-ancestors 'self'"),
                "unexpected recovery CSP: {rec_csp}"
            );
            assert_eq!(header_value(&rec_resp, "x-frame-options").as_deref(), Some("SAMEORIGIN"));

            // 3. Mount UI HTML at `/ui` and check #915 headers on served index.html as well.
            let work = tempfile::tempdir().unwrap();
            let dist = work.path().join("dist");
            std::fs::create_dir_all(&dist).unwrap();
            std::fs::write(dist.join("index.html"), "<html>ui-csp-check</html>").unwrap();
            let _ui_reg = rpc
                .manager
                .web()
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/ui",
                    dir: &dist,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: rpc.anchor_host().unwrap().instance_id,
                    owner_session_id: Rc::new(RefCell::new(Some(sid))),
                    plugin: Some("web-ui".into()),
                    declarative: false,
                })
                .unwrap();

            let accept3 = one_shot(Rc::clone(&rpc), token_a);
            let raw3 = format!("GET /ui/ HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n");
            let req3 = raw_http(addr, &raw3);
            let ((), ui_resp) = tokio::join!(accept3, req3);
            let (ui_head, ui_body) = split_http_head_body(&ui_resp);
            assert!(ui_head.starts_with("HTTP/1.1 200"), "{ui_resp}");
            assert!(ui_body.contains("ui-csp-check"), "{ui_body}");
            let ui_csp = header_value(&ui_resp, "content-security-policy").expect("UI HTML CSP header");
            assert!(ui_csp.contains("default-src 'self'") && ui_csp.contains("frame-ancestors 'self'"), "{ui_csp}");
            assert_eq!(header_value(&ui_resp, "x-frame-options").as_deref(), Some("SAMEORIGIN"));

            // 4. Instance 3 (rotated token_b): old cookie must be rejected.
            let accept4 = one_shot(Rc::clone(&rpc), token_b);
            let raw4 = format!("GET /ui/ HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n");
            let req4 = raw_http(addr, &raw4);
            let ((), rot_resp) = tokio::join!(accept4, req4);
            assert!(
                !rot_resp.starts_with("HTTP/1.1 200"),
                "cookie signed with old token must fail after rotation: {rot_resp}"
            );

            task.abort();
            let _ = task.await;
            tokio::time::timeout(Duration::from_secs(3), rpc.manager.shutdown_all()).await.unwrap();
        })
        .await;
}

/// `#1051`: Remote WebSocket transports (`remote_transport = true`) must reject host-path image
/// attachments (`Op::ImagePath`) on `agent.prompt` and `ui.send_editor` with `-32602` telling the
/// caller to pass inline base64 `data`, while local transports allow valid workspace image paths and
/// remote WebSocket connections still accept inline base64 `data`.
#[tokio::test]
async fn ws_rpc_rejects_image_path_while_local_allows_and_ws_inline_data_works() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let token = "ws-image-path-token-0123456789abcdef";
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_web_rpc(json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "preset": "auto" } },
                "webserver": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": 0,
                    "token": token,
                    "accept_partial": ["fs_host_protect"]
                }
            }))
            .await;

            // 1x1 PNG in workspace cwd.
            let png_bytes: &[u8] = &[
                0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00,
                0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00,
                0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01,
                0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
            ];
            let rt = rpc.manager.session(&sid).unwrap();
            let img_path = rt.host.cwd.join("sample.png");
            std::fs::write(&img_path, png_bytes).unwrap();
            let png_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, png_bytes);

            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;

            // 1. Local stdio/socket transport allows `Op::ImagePath`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} }
                }),
            )
            .await;
            assert!(read_reply(&mut cr, 1).await["error"].is_null());

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "agent.prompt",
                    "params": {
                        "session_id": sid,
                        "input": [
                            { "type": "text", "text": "local image" },
                            { "type": "image", "path": "sample.png" }
                        ]
                    }
                }),
            )
            .await;
            let local_prompt = read_reply(&mut cr, 2).await;
            assert!(local_prompt["error"].is_null(), "local transport must allow image path: {local_prompt}");
            let tid = local_prompt["result"]["turn_id"].as_str().unwrap();
            rpc_send(
                &mut cw,
                json!({ "jsonrpc": "2.0", "id": 3, "method": "agent.wait", "params": { "session_id": sid, "turn_id": tid } }),
            )
            .await;
            assert!(read_reply(&mut cr, 3).await["error"].is_null());

            // 2. Remote WebSocket transport (Principal::Owner, remote_transport = true) rejects `Op::ImagePath`.
            let mut req = format!("ws://{addr}/rpc").into_client_request().unwrap();
            req.headers_mut().insert("x-mare-token", token.parse().unwrap());
            let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

            ws.send(Message::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "initialize",
                    "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": { "ui": true } }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let ws_init: J = serde_json::from_str(&ws_next_text_matching(&mut ws, "\"id\":10").await).unwrap();
            assert!(ws_init["error"].is_null(), "{ws_init}");

            ws.send(Message::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "agent.prompt",
                    "params": {
                        "session_id": sid,
                        "input": [
                            { "type": "text", "text": "remote image" },
                            { "type": "image", "path": "sample.png" }
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let ws_prompt_err: J = serde_json::from_str(&ws_next_text_matching(&mut ws, "\"id\":11").await).unwrap();
            assert_eq!(ws_prompt_err["error"]["code"], codes::INVALID_PARAMS, "{ws_prompt_err}");
            assert!(
                ws_prompt_err["error"]["message"].as_str().unwrap_or("").contains("inline base64 `data`"),
                "expected inline base64 guidance in error: {ws_prompt_err}"
            );

            ws.send(Message::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "text": "send editor path",
                        "attachments": [{ "kind": "image", "path": "sample.png" }]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let ws_editor_err: J = serde_json::from_str(&ws_next_text_matching(&mut ws, "\"id\":12").await).unwrap();
            assert_eq!(ws_editor_err["error"]["code"], codes::INVALID_PARAMS, "{ws_editor_err}");
            assert!(
                ws_editor_err["error"]["message"].as_str().unwrap_or("").contains("inline base64 `data`"),
                "expected inline base64 guidance on ui.send_editor: {ws_editor_err}"
            );

            // 3. Remote WebSocket inline base64 `data` continues working cleanly.
            ws.send(Message::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 13,
                    "method": "agent.prompt",
                    "params": {
                        "session_id": sid,
                        "input": [
                            { "type": "text", "text": "inline image" },
                            { "type": "image", "data": png_b64, "mime": "image/png" }
                        ]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let ws_inline_ok: J = serde_json::from_str(&ws_next_text_matching(&mut ws, "\"id\":13").await).unwrap();
            assert!(ws_inline_ok["error"].is_null(), "inline base64 image must work over WS: {ws_inline_ok}");
            let tid2 = ws_inline_ok["result"]["turn_id"].as_str().unwrap();
            ws.send(Message::Text(
                json!({ "jsonrpc": "2.0", "id": 14, "method": "agent.wait", "params": { "session_id": sid, "turn_id": tid2 } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let ws_wait: J = serde_json::from_str(&ws_next_text_matching(&mut ws, "\"id\":14").await).unwrap();
            assert!(ws_wait["error"].is_null(), "{ws_wait}");

            let _ = ws.close(None).await;
            drop((cw, cr));
            srv.shutdown().await;
            task.abort();
            let _ = task.await;
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transport_ping_and_healthz_survive_3s_lua_localset_stall() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let plugins_dir = dir.path().join(".mare").join("plugins");
            std::fs::create_dir_all(&plugins_dir).unwrap();
            let entered_label = format!("stall_probe:entered:{}", std::process::id());
            let token = "test-stall-token-0123456789abcdef";
            std::fs::write(
                plugins_dir.join("stall_probe.lua"),
                format!(
                    r#"return {{
    name = "stall_probe",
    inject = {{ "webserver" }},
    apply = function(ctx)
        ctx.webserver:register_route("/stall-localset", {{
            method = "GET",
            handle = function()
                mare.profile.mark("{entered_label}")
                local t0 = mare.task.now()
                while (mare.task.now() - t0) < 3000 do
                end
                return {{ status = 200, body = "stalled" }}
            end,
        }})
    end,
}}"#
                ),
            )
            .unwrap();

            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": token,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = crate::web::start_host_webserver_with_overrides(
                &rpc,
                &cfg,
                None,
                crate::web::WebTransportOverrides {
                    ws_ping_interval: Some(Duration::from_millis(150)),
                    ws_pong_timeout: Some(Duration::from_millis(400)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let addr = srv.addr;

            let ping_count = Arc::new(AtomicUsize::new(0));
            let stop_hold = Arc::new(AtomicBool::new(false));
            let (ws_ready_tx, ws_ready_rx) = tokio::sync::oneshot::channel::<()>();
            let ping_count_ws = Arc::clone(&ping_count);
            let stop_hold_ws = Arc::clone(&stop_hold);
            let ws_url = format!("ws://{addr}/rpc?token={token}");
            let ws_task = tokio::spawn(async move {
                let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
                ws.send(Message::Text(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
                let _ = ws_next_text_matching(&mut ws, "\"id\":1").await;
                let _ = ws_ready_tx.send(());

                while !stop_hold_ws.load(Ordering::Acquire) {
                    match tokio::time::timeout(Duration::from_millis(50), ws.next()).await {
                        Ok(Some(Ok(Message::Ping(p)))) => {
                            ping_count_ws.fetch_add(1, Ordering::AcqRel);
                            ws.send(Message::Pong(p)).await.unwrap();
                        }
                        Ok(Some(Ok(Message::Text(_)))) | Ok(Some(Ok(Message::Pong(_)))) | Err(_) => {}
                        Ok(Some(Ok(Message::Close(cf)))) => {
                            panic!("WS dropped with Close during 3s Lua stall: {cf:?}");
                        }
                        Ok(Some(Err(e))) => panic!("WS errored during 3s Lua stall: {e}"),
                        Ok(None) => panic!("WS closed unexpectedly during 3s Lua stall"),
                        Ok(Some(Ok(other))) => panic!("unexpected WS frame during 3s Lua stall: {other:?}"),
                    }
                }

                // Connection must remain usable for RPC once LocalSet resumes.
                ws.send(Message::Text(
                    json!({ "jsonrpc": "2.0", "id": 2, "method": "webserver.get", "params": {} }).to_string().into(),
                ))
                .await
                .unwrap();
                let reply = tokio::time::timeout(Duration::from_secs(3), ws_next_text_matching(&mut ws, "\"id\":2"))
                    .await
                    .expect("post-stall webserver.get timed out");
                let parsed: J = serde_json::from_str(&reply).unwrap();
                assert!(parsed["error"].is_null(), "post-stall RPC failed: {parsed}");
            });

            ws_ready_rx.await.unwrap();

            // Trigger the 3s blocking Lua callback on the LocalSet from a worker task.
            let stall_task = tokio::spawn(async move {
                let resp = raw_http_with_timeout(
                    addr,
                    &format!("GET /stall-localset HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
                    Duration::from_secs(10),
                )
                .await;
                assert!(resp.starts_with("HTTP/1.1 200") && resp.contains("stalled"), "{resp}");
            });

            // Wait until the Lua callback is actively holding the LocalSet, then probe /healthz.
            let entered_probe = entered_label.clone();
            let health_task = tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !mare_shared::profile::entries().iter().any(|e| e.label == entered_probe) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("Lua stall callback did not enter within 5s");

                for i in 0..3 {
                    let t0 = std::time::Instant::now();
                    let resp = tokio::time::timeout(
                        Duration::from_secs(2),
                        raw_http(addr, &format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")),
                    )
                    .await
                    .expect("/healthz timed out during 3s Lua stall");
                    let elapsed = t0.elapsed();
                    assert!(resp.starts_with("HTTP/1.1 200"), "/healthz failed on probe {i}: {resp}");
                    assert!(
                        elapsed < Duration::from_millis(500),
                        "/healthz took {elapsed:?} (>= 500ms) on probe {i} during 3s Lua stall"
                    );
                    if i < 2 {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                    }
                }
            });

            tokio::time::timeout(Duration::from_secs(10), health_task)
                .await
                .expect("health_task timed out")
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), stall_task)
                .await
                .expect("stall_task timed out")
                .unwrap();

            let pings = ping_count.load(Ordering::Acquire);
            assert!(pings >= 5, "expected >= 5 WS pings during 3s Lua stall, got {pings}");
            stop_hold.store(true, Ordering::Release);
            tokio::time::timeout(Duration::from_secs(5), ws_task)
                .await
                .expect("ws_task timed out")
                .unwrap();

            srv.shutdown().await;
            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn serve_with_io_does_not_execute_buffered_requests_after_writer_terminates() {
    struct CountingReader {
        inner: super::ChannelMessageReader,
        reads: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl super::RpcMessageReader for CountingReader {
        async fn next_message(&mut self, max: usize) -> super::Line {
            let line = self.inner.next_message(max).await;
            self.reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            line
        }
    }

    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);

            for trial in 0..20 {
                let (inbound_tx, inbound_rx) = tokio::sync::mpsc::channel(8);
                inbound_tx
                    .send(super::Line::Text(
                        json!({
                            "jsonrpc": "2.0",
                            "id": trial,
                            "method": "initialize",
                            "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} }
                        })
                        .to_string(),
                    ))
                    .await
                    .unwrap();
                let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let reader =
                    CountingReader { inner: super::ChannelMessageReader::new(inbound_rx), reads: reads.clone() };
                let (out_tx, out_rx) = tokio::sync::mpsc::channel(8);
                drop(out_rx);
                let writer = tokio::spawn(async { Ok(()) });
                // Ensure the writer JoinHandle is already Poll::Ready before serve_with_io enters select!.
                while !writer.is_finished() {
                    tokio::task::yield_now().await;
                }
                super::serve_with_io(
                    rpc.clone(),
                    reader,
                    out_tx,
                    writer,
                    None,
                    Principal::Owner,
                    false,
                    true,
                    None,
                    std::future::pending(),
                )
                .await;
                assert_eq!(
                    reads.load(std::sync::atomic::Ordering::Acquire),
                    0,
                    "trial {trial}: serve_with_io consumed buffered request after writer already terminated"
                );
            }

            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn host_webserver_drop_cancels_listener_and_tasks() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": "test-drop-token-0123456789abcdef",
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;

            // Keep an idle HTTP keep-alive connection open, then drop `srv` without calling shutdown().
            let mut keepalive = TcpStream::connect(addr).await.unwrap();
            keepalive
                .write_all(
                    format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: keep-alive\r\n\r\n").as_bytes(),
                )
                .await
                .unwrap();
            let mut head = vec![0u8; 512];
            let n = tokio::time::timeout(Duration::from_secs(2), keepalive.read(&mut head)).await.unwrap().unwrap();
            let head_str = String::from_utf8_lossy(&head[..n]);
            assert!(head_str.starts_with("HTTP/1.1 200"), "{head_str}");

            drop(srv);

            let mut eof_buf = [0u8; 16];
            let eof_n = tokio::time::timeout(Duration::from_secs(2), keepalive.read(&mut eof_buf))
                .await
                .expect("HostWebServer::drop must cancel keep-alive connection and tasks")
                .unwrap();
            assert_eq!(eof_n, 0, "expected EOF on keep-alive connection after HostWebServer::drop");

            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_client_disconnect_cancels_local_route_handler() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let plugins_dir = dir.path().join(".mare").join("plugins");
            std::fs::create_dir_all(&plugins_dir).unwrap();
            let token = "test-cancel-route-0123456789abcdef";
            let entered_label = format!("route_cancel:entered:{}", std::process::id());
            let completed_label = format!("route_cancel:completed:{}", std::process::id());
            let closed_label = format!("route_cancel:closed:{}", std::process::id());
            std::fs::write(
                plugins_dir.join("slow_route.lua"),
                format!(
                    r#"return {{
    name = "slow_route",
    inject = {{ "webserver" }},
    apply = function(ctx)
        ctx.webserver:register_route("/slow-disconnect", {{
            method = "GET",
            handle = function()
                local _cleanup <close> = setmetatable({{}}, {{
                    __close = function()
                        mare.profile.mark("{closed_label}")
                    end,
                }})
                mare.profile.mark("{entered_label}")
                mare.task.sleep(5000)
                mare.profile.mark("{completed_label}")
                return {{ status = 200, body = "finished" }}
            end,
        }})
    end,
}}"#
                ),
            )
            .unwrap();

            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": token,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;

            let mut client = TcpStream::connect(addr).await.unwrap();
            client
                .write_all(
                    format!(
                        "GET /slow-disconnect HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            tokio::time::timeout(Duration::from_secs(3), async {
                while !mare_shared::profile::entries().iter().any(|e| e.label == entered_label) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("slow route did not enter within 3s");

            // Abruptly disconnect client -> hyper cancels handle_http_request -> reply.closed() cancels Lua route.
            drop(client);

            tokio::time::timeout(Duration::from_millis(500), async {
                while !mare_shared::profile::entries().iter().any(|e| e.label == closed_label) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("route handler was not cancelled on HTTP client disconnect within 500ms");

            assert!(
                !mare_shared::profile::entries().iter().any(|e| e.label == completed_label),
                "cancelled route handler must not run past mare.task.sleep(5000)"
            );

            srv.shutdown().await;
            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_inbound_saturation_returns_32000_and_preserves_connection_and_lifecycle() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let plugins_dir = dir.path().join(".mare").join("plugins");
            std::fs::create_dir_all(&plugins_dir).unwrap();
            let token = "test-ws-overload-token-0123456789";
            let entered_label = format!("ws_overload_stall:entered:{}", std::process::id());
            std::fs::write(
                plugins_dir.join("ws_overload_stall.lua"),
                format!(
                    r#"return {{
    name = "ws_overload_stall",
    inject = {{ "webserver" }},
    apply = function(ctx)
        ctx.webserver:register_route("/stall-for-ws-overload", {{
            method = "GET",
            handle = function()
                mare.profile.mark("{entered_label}")
                local t0 = mare.task.now()
                while (mare.task.now() - t0) < 400 do
                end
                return {{ status = 200, body = "resumed" }}
            end,
        }})
    end,
}}"#
                ),
            )
            .unwrap();

            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": token,
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = crate::web::start_host_webserver_with_overrides(
                &rpc,
                &cfg,
                None,
                crate::web::WebTransportOverrides {
                    ws_ping_interval: Some(Duration::from_millis(80)),
                    ws_pong_timeout: Some(Duration::from_millis(500)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let addr = srv.addr;

            let ws_url = format!("ws://{addr}/rpc?token={token}");
            let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
            ws.send(Message::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": { "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let _ = ws_next_text_matching(&mut ws, "\"id\":1").await;

            // Trigger 400ms LocalSet stall via HTTP so inbound_tx fills up on the worker pool.
            let stall_http = tokio::spawn(async move {
                let resp = raw_http_with_timeout(
                    addr,
                    &format!(
                        "GET /stall-for-ws-overload HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                    ),
                    Duration::from_secs(5),
                )
                .await;
                assert!(resp.starts_with("HTTP/1.1 200") && resp.contains("resumed"), "{resp}");
            });

            let flood_ws = tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(3), async {
                    while !mare_shared::profile::entries().iter().any(|e| e.label == entered_label) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("LocalSet stall did not start");

                // Flood 72 status.get requests while the LocalSet is stalled (channel capacity = 64).
                for id in 100..172 {
                    ws.send(Message::Text(
                        json!({ "jsonrpc": "2.0", "id": id, "method": "status.get", "params": {} })
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                }

                let mut overloaded_ids = Vec::new();
                let mut ok_ids = Vec::new();
                let mut pings = 0usize;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                while overloaded_ids.len() + ok_ids.len() < 72 {
                    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                    assert!(
                        !rem.is_zero(),
                        "timed out waiting for 72 replies: ok={} overloaded={}",
                        ok_ids.len(),
                        overloaded_ids.len()
                    );
                    match tokio::time::timeout(rem, ws.next()).await.unwrap() {
                        Some(Ok(Message::Text(t))) => {
                            let v: J = serde_json::from_str(&t).unwrap();
                            if let Some(id) = v["id"].as_i64()
                                && (100..172).contains(&id)
                            {
                                if v["error"]["data"]["code"] == "overloaded" {
                                    assert_eq!(v["error"]["code"], -32000, "{v}");
                                    assert_eq!(v["error"]["message"], "Server overloaded; retry later.", "{v}");
                                    overloaded_ids.push(id);
                                } else if v["error"].is_null() {
                                    ok_ids.push(id);
                                } else {
                                    panic!("unexpected RPC error for id {id}: {v}");
                                }
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            pings += 1;
                            ws.send(Message::Pong(p)).await.unwrap();
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        other => panic!("unexpected WS frame during saturation test: {other:?}"),
                    }
                }
                assert!(
                    !overloaded_ids.is_empty(),
                    "expected at least some -32000 overload rejections when flooding 72 requests into 64-slot queue"
                );
                assert_eq!(ok_ids.len(), 64, "expected all 64 queued requests to drain and succeed; got {ok_ids:?}");
                assert!(pings >= 1, "expected WS pings to keep working during saturation");

                // Connection must still respond cleanly to shutdown (Close 1000).
                ws
            });

            stall_http.await.unwrap();
            let mut ws = flood_ws.await.unwrap();
            srv.shutdown().await;
            let close_outcome = tokio::time::timeout(Duration::from_secs(2), read_ws_close(&mut ws, true))
                .await
                .expect("WS shutdown close timed out");
            assert_eq!(close_outcome, WsCloseOutcome::Closed(Some(1000)));
            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}

#[tokio::test]
async fn mark_shutting_down_makes_readyz_503_while_healthz_stays_200() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let opts = HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "webserver": {
                        "enabled": true,
                        "host": "127.0.0.1",
                        "port": 0,
                        "token": "test-readyz-token-0123456789abcdef",
                        "accept_partial": ["fs_host_protect"]
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), false);
            let cfg = rt.host.config();
            let mut srv = start_host_webserver(&rpc, &cfg, None).await.unwrap();
            let addr = srv.addr;

            let ready_before =
                raw_http(addr, &format!("GET /readyz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
            assert!(
                ready_before.starts_with("HTTP/1.1 200") && ready_before.contains(r#"{"status":"ready"}"#),
                "expected 200 ready before shutdown: {ready_before}"
            );
            let health_before =
                raw_http(addr, &format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
            assert!(
                health_before.starts_with("HTTP/1.1 200") && health_before.contains(r#"{"status":"alive"}"#),
                "expected 200 alive before shutdown: {health_before}"
            );

            srv.mark_shutting_down();

            let ready_during =
                raw_http(addr, &format!("GET /readyz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
            assert!(
                ready_during.starts_with("HTTP/1.1 503") && ready_during.contains(r#"{"status":"shutting_down"}"#),
                "expected 503 shutting_down after mark_shutting_down: {ready_during}"
            );
            let head_ready_during =
                raw_http(addr, &format!("HEAD /readyz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
            assert!(
                head_ready_during.starts_with("HTTP/1.1 503"),
                "expected HEAD /readyz 503 after mark_shutting_down: {head_ready_during}"
            );
            let health_during =
                raw_http(addr, &format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
            assert!(
                health_during.starts_with("HTTP/1.1 200") && health_during.contains(r#"{"status":"alive"}"#),
                "expected /healthz to remain 200 alive during shutdown: {health_during}"
            );

            srv.shutdown().await;
            let _ = rpc.manager.shutdown_all().await;
            drop(guard);
        })
        .await;
}
