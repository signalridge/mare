//! `mare.http.websocket` through an HTTP(S) proxy: the CONNECT tunnel on the wire, proxy
//! credentials, fail-closed refusals, and `wss://` inside the tunnel (TLS-in-TLS for an https proxy).
//! Reference tests: Codex websocket-client/src/dialer_tests.rs:207,212,584 and magpie
//! internal/netproxy/dial_test.go:87,107.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mlua::Lua;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message;

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// A test CA, a server acceptor for 127.0.0.1 signed by it, and a client config trusting only it.
fn test_tls() -> (TlsAcceptor, Arc<rustls::ClientConfig>) {
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.distinguished_name.push(rcgen::DnType::CommonName, "mare test ws CA");
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&ca, ca_key);
    let mut leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    leaf.is_ca = rcgen::IsCa::ExplicitNoCa;
    leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
    let server = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf_cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
        )
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca_cert.der().clone()).unwrap();
    let client = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (TlsAcceptor::from(Arc::new(server)), Arc::new(client))
}

/// A loopback WebSocket server (TLS when `tls` is given) that echoes text frames and counts the
/// TCP connections it accepted.
async fn echo_server(tls: Option<TlsAcceptor>) -> (u16, Arc<AtomicUsize>) {
    async fn echo<S: AsyncRead + AsyncWrite + Unpin>(s: S) {
        let Ok(mut ws) = tokio_tungstenite::accept_async(s).await else { return };
        while let Some(Ok(m)) = ws.next().await {
            if m.is_text() && ws.send(m).await.is_err() {
                return;
            }
        }
    }
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let n = accepted.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = l.accept().await {
            n.fetch_add(1, Ordering::SeqCst);
            let tls = tls.clone();
            tokio::spawn(async move {
                match tls {
                    Some(a) => {
                        if let Ok(s) = a.accept(tcp).await {
                            echo(s).await;
                        }
                    }
                    None => echo(tcp).await,
                }
            });
        }
    });
    (port, accepted)
}

/// A loopback CONNECT proxy (TLS to it when `tls` is given): records each request head, then
/// answers `refuse` (a status line) or tunnels to 127.0.0.1:<the requested port>.
async fn connect_proxy(refuse: Option<&'static str>, tls: Option<TlsAcceptor>) -> (u16, Arc<Mutex<Vec<String>>>) {
    async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
        mut c: S,
        refuse: Option<&'static str>,
        seen: Arc<Mutex<Vec<String>>>,
    ) {
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if c.read(&mut b).await.unwrap_or(0) == 0 {
                return;
            }
            head.push(b[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        seen.lock().unwrap().push(head.clone());
        if let Some(line) = refuse {
            let _ = c.write_all(format!("{line}\r\nContent-Length: 0\r\n\r\n").as_bytes()).await;
            return;
        }
        let port: u16 =
            head.split_whitespace().nth(1).and_then(|t| t.rsplit(':').next()).and_then(|p| p.parse().ok()).unwrap_or(0);
        let Ok(mut t) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else { return };
        if c.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.is_ok() {
            let _ = tokio::io::copy_bidirectional(&mut c, &mut t).await;
        }
    }
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = l.accept().await {
            let (tls, seen) = (tls.clone(), s2.clone());
            tokio::spawn(async move {
                match tls {
                    Some(a) => {
                        if let Ok(s) = a.accept(tcp).await {
                            serve(s, refuse, seen).await;
                        }
                    }
                    None => serve(tcp, refuse, seen).await,
                }
            });
        }
    });
    (port, seen)
}

fn lua_with_websocket() -> Lua {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    let http = lua.create_table().unwrap();
    crate::task::install(&lua, &mare).unwrap();
    crate::ws::install(&lua, &http).unwrap();
    mare.set("http", http).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua
}

/// `HTTP <status>` is how the caller recognises the server's own answer to the handshake.
fn reads_as_handshake_status(err: &str) -> bool {
    err.match_indices("HTTP ").any(|(i, _)| err[i + 5..].starts_with(|c: char| c.is_ascii_digit()))
}

#[tokio::test]
async fn the_proxy_option_tunnels_the_websocket_with_proxy_credentials() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = lua_with_websocket();
            let (ws_port, accepted) = echo_server(None).await;
            let (proxy_port, seen) = connect_proxy(None, None).await;
            let echoed: String = lua
                .load(format!(
                    r#"
                    local c = mare.http.websocket({{ url = "ws://127.0.0.1:{ws_port}/", proxy = "http://u:p@127.0.0.1:{proxy_port}" }})
                    c:send("hi")
                    return c:recv({{ idle_ms = 5000 }})
                    "#
                ))
                .eval_async()
                .await
                .unwrap();
            assert_eq!(echoed, "hi");
            let seen = seen.lock().unwrap().clone();
            assert_eq!(seen.len(), 1, "{seen:?}");
            let mut lines = seen[0].lines();
            assert_eq!(lines.next(), Some(format!("CONNECT 127.0.0.1:{ws_port} HTTP/1.1").as_str()));
            assert!(lines.any(|l| l == "Proxy-Authorization: Basic dTpw"), "{seen:?}");
            assert_eq!(accepted.load(Ordering::SeqCst), 1);
        })
        .await;
}

#[tokio::test]
async fn a_refused_tunnel_fails_closed_without_a_direct_connection() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = lua_with_websocket();
            let (ws_port, accepted) = echo_server(None).await;
            for status in ["HTTP/1.1 403 Forbidden", "HTTP/1.1 407 Proxy Authentication Required"] {
                let (proxy_port, seen) = connect_proxy(Some(status), None).await;
                let (ok, err): (bool, String) = lua
                    .load(format!(
                        r#"
                        local ok, e = pcall(mare.http.websocket, {{ url = "ws://127.0.0.1:{ws_port}/", proxy = "http://u:sekrit@127.0.0.1:{proxy_port}" }})
                        return ok, tostring(e)
                        "#
                    ))
                    .eval_async()
                    .await
                    .unwrap();
                assert!(!ok, "{status}: the connection must fail");
                assert_eq!(seen.lock().unwrap().len(), 1, "{status}: the proxy was asked");
                assert!(err.contains(status), "{status}: the proxy's answer is in the error: {err}");
                assert!(!err.contains("sekrit"), "{status}: proxy credentials leaked: {err}");
                assert!(!reads_as_handshake_status(&err), "{status}: reads as the server's handshake answer: {err}");
            }
            assert_eq!(accepted.load(Ordering::SeqCst), 0, "no direct connection after a refusal");
        })
        .await;
}

#[tokio::test]
async fn wss_runs_inside_the_tunnel_of_an_http_and_an_https_proxy() {
    let (acceptor, client) = test_tls();
    let (ws_port, accepted) = echo_server(Some(acceptor.clone())).await;
    for proxy_tls in [false, true] {
        let (proxy_port, seen) = connect_proxy(None, proxy_tls.then(|| acceptor.clone())).await;
        let proxy = format!("{}://127.0.0.1:{proxy_port}", if proxy_tls { "https" } else { "http" });
        let mut ws = crate::ws::connect_with(
            &format!("wss://127.0.0.1:{ws_port}/"),
            vec![],
            Duration::from_secs(5),
            None,
            Some(&proxy),
            Some(client.clone()),
        )
        .await
        .unwrap_or_else(|e| panic!("{proxy}: {e}"));
        ws.send(Message::Text("hi".into())).await.unwrap();
        let reply = ws.next().await.unwrap().unwrap();
        assert_eq!(reply.into_text().unwrap(), "hi", "{proxy}");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{proxy}: {seen:?}");
        assert!(seen[0].starts_with(&format!("CONNECT 127.0.0.1:{ws_port} HTTP/1.1\r\n")), "{proxy}: {seen:?}");
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 2, "each WebSocket reached the server through its proxy");
}
