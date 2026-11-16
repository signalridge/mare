//! FR11/LZ226 (terra b24-1600): a forwarded human approval is bound by `approvalTimeoutMs`
//! (none by default), never by the ordinary `callbackTimeoutMs`. Driven over the real RPC
//! server with a paused clock: once approval.request arrives, the clock jumps far past the
//! 30 ms callback timeout and every woken task runs; then no `$/cancelRequest` may have been
//! sent, `state.get` must report the turn busy and not cancelled, and answering the original
//! request must still run the command.

use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

#[tokio::test(start_paused = true)]
async fn a_forwarded_approval_outlives_the_callback_timeout_and_can_still_be_answered() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([
                {"tool_calls": [{"name": "bash", "arguments": {"command": "touch approved-ran", "sandbox_permissions": "all", "justification": "test"}}]},
                {"text": "done"}
            ]);
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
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
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"approvals":true},"callbackTimeoutMs":30}})).await;
            while rpc_read(&mut cr).await["id"] != 1 {}
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"prompt","params":{"text":"go"}})).await;
            let ask = loop {
                let m = rpc_read(&mut cr).await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };

            // far past callbackTimeoutMs; let every task the jump woke run before asking
            tokio::time::advance(Duration::from_secs(60)).await;
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":99,"method":"state.get","params":{}})).await;
            let state = loop {
                let m = rpc_read(&mut cr).await;
                assert_ne!(m["method"], "$/cancelRequest", "the approval was cancelled at callbackTimeoutMs: {m}");
                assert!(!(m["method"] == "event" && m["params"]["type"] == "agent/end"), "the turn ended: {m}");
                if m["id"] == 99 {
                    break m;
                }
            };
            assert!(state.get("error").is_none(), "{state}");
            assert_eq!(state["result"]["busy"], true, "the turn must still be waiting for the approval: {state}");
            assert_eq!(state["result"]["turn_cancelled"], false, "{state}");

            // the original request is still live: answering it runs the command
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":ask["id"],"result":{"decision":"allow"}})).await;
            loop {
                let m = rpc_read(&mut cr).await;
                if m["method"] == "event" && m["params"]["type"] == "agent/end" {
                    break;
                }
            }
            assert!(dir.path().join("approved-ran").exists(), "the late-but-valid approval did not run the command");
            drop(cw);
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}
