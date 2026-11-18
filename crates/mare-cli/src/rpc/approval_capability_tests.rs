//! `capabilities.approvals` follows its changes across re-`initialize` (rust-native-host step 4
//! review): turned on twice, the host is asked once per approval; turned off, it is asked no
//! more, and the approval it was being asked at that moment ends (a deny) instead of waiting for
//! an answer nobody gives. Driven over the real RPC server.

use super::tests::{HOST_LOCK, rpc_send};
use super::*;

type Reader = BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
type Writer = tokio::io::WriteHalf<tokio::io::DuplexStream>;

/// A human approval per scripted turn: `touch <file>` asks for full access in a read-only session.
fn turn(file: &str) -> J {
    json!({"tool_calls": [{"name": "bash", "arguments": {"command": format!("touch {file}"), "sandbox_permissions": "all", "justification": "test"}}]})
}

async fn start(dir: &std::path::Path, script: J) -> (Arc<Host>, tokio::task::JoinHandle<()>, Reader, Writer) {
    let host = Host::new(mare_host::HostOptions {
        cwd: dir.to_owned(),
        mode: mare_plugin::Mode::Print,
        config: json!({"model": "faux/echo", "plugins": {"provider-faux": {"script_json": script.to_string()}}}),
        load_init: false,
        project_trusted: false,
        args: json!({"no_session": true, "permission": "read-only"}),
        no_user_plugins: true,
    })
    .await
    .unwrap();
    let (client, server) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(server);
    let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
    let (cr, cw) = tokio::io::split(client);
    (host, server_task, BufReader::new(cr), cw)
}

async fn next(cr: &mut Reader, stage: &str) -> J {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), cr.read_line(&mut line))
        .await
        .unwrap_or_else(|_| panic!("no message while waiting for {stage}"))
        .unwrap();
    serde_json::from_str(&line).unwrap()
}

async fn initialize(cr: &mut Reader, cw: &mut Writer, id: u64, approvals: bool) {
    rpc_send(
        cw,
        json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":{"capabilities":{"approvals":approvals}}}),
    )
    .await;
    while next(cr, "the initialize response").await["id"] != id {}
}

fn is_turn_end(m: &J) -> bool {
    m["method"] == "event" && m["params"]["type"] == "agent/end"
}

#[tokio::test]
async fn approvals_turned_on_twice_ask_the_host_once() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let (host, server_task, mut cr, mut cw) = start(dir.path(), json!([turn("ran"), {"text": "done"}])).await;
            initialize(&mut cr, &mut cw, 1, true).await;
            initialize(&mut cr, &mut cw, 2, true).await;
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":3,"method":"prompt","params":{"text":"go"}})).await;
            let mut asked = 0;
            loop {
                let m = next(&mut cr, "the approved turn's end").await;
                if m["method"] == "approval.request" {
                    asked += 1;
                    assert_eq!(asked, 1, "the same approval was forwarded to the host again: {m}");
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":m["id"],"result":{"decision":"allow"}})).await;
                }
                if is_turn_end(&m) {
                    break;
                }
            }
            assert_eq!(asked, 1, "the approval was never forwarded");
            assert!(dir.path().join("ran").exists(), "the approved command did not run");
            drop(cw);
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn approvals_turned_off_end_the_pending_request_and_ask_no_more() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([turn("first"), {"text": "done"}, turn("second"), {"text": "done"}]);
            let (host, server_task, mut cr, mut cw) = start(dir.path(), script).await;
            initialize(&mut cr, &mut cw, 1, true).await;
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"prompt","params":{"text":"go"}})).await;
            let ask = loop {
                let m = next(&mut cr, "approval.request").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };

            // withdrawn while the host is being asked: the request is cancelled (ahead of the
            // initialize answer) and the turn ends
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{"capabilities":{"approvals":false}}}),
            )
            .await;
            let mut cancelled = false;
            loop {
                let m = next(&mut cr, "the end of the approval pending when approvals were withdrawn").await;
                assert_ne!(m["method"], "approval.request", "asked again after approvals were withdrawn: {m}");
                cancelled |= m["method"] == "$/cancelRequest" && m["params"]["id"] == ask["id"];
                if is_turn_end(&m) {
                    break;
                }
            }
            assert!(cancelled, "the pending approval.request was not cancelled");

            // and the next approval is decided without asking the host
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"prompt","params":{"text":"again"}})).await;
            let mut decided = false;
            loop {
                let m = next(&mut cr, "the second turn's end").await;
                assert_ne!(m["method"], "approval.request", "asked after approvals were withdrawn: {m}");
                decided |= m["method"] == "event" && m["params"]["type"] == "tool/approval-result";
                if is_turn_end(&m) {
                    break;
                }
            }
            assert!(decided, "the second turn reached no approval");
            assert!(!dir.path().join("first").exists() && !dir.path().join("second").exists());
            drop(cw);
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}
