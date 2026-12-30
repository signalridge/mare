//! RPC wire tests verifying forwarded approvals and MCP elicitation report `ui/wait-started` /
//! `ui/wait-completed` and `status/changed` `blocked` across answer, cancel, and reconnect.

use super::rpc_harness::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

async fn start_host(dir: &std::path::Path, script: J) -> Arc<Host> {
    Host::new(mare_host::HostOptions {
        cwd: dir.to_owned(),
        mode: mare_plugin::Mode::Print,
        config: json!({
            "model": "faux/echo",
            "plugins": {
                "permissions": { "preset": "read-only" },
                "status": { "enabled": true },
                "provider-faux": { "script_json": script.to_string() }
            }
        }),
        load_init: false,
        project_trusted: false,
        args: json!({"no_session": true}),
        no_user_plugins: true,
    })
    .await
    .unwrap()
}

async fn session_id(host: &Host) -> String {
    call_service(host, "session", "info", vec![]).await.unwrap()["session_id"].as_str().unwrap().to_string()
}

async fn subscribe_wait_events(
    cr: &mut (impl AsyncBufReadExt + Unpin),
    cw: &mut (impl AsyncWrite + Unpin),
    id: u64,
    sid: &str,
) {
    rpc_send(
        cw,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "events.subscribe",
            "params": {
                "session_id": sid,
                "include": [
                    "status/changed",
                    "ui/wait-started",
                    "ui/wait-completed",
                    "interaction/requested",
                    "interaction/resolved",
                    "turn/completed"
                ]
            }
        }),
    )
    .await;
    loop {
        let m = rpc_read(cr).await;
        if m["id"] == id {
            assert!(m["error"].is_null(), "events.subscribe failed: {m}");
            break;
        }
    }
}

async fn initialize(cr: &mut (impl AsyncBufReadExt + Unpin), cw: &mut (impl AsyncWrite + Unpin), id: u64, caps: J) {
    rpc_send(
        cw,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": { "protocol_version": proto::PROTOCOL_VERSION, "capabilities": caps }
        }),
    )
    .await;
    loop {
        let m = rpc_read(cr).await;
        if m["id"] == id {
            assert!(m["error"].is_null(), "initialize failed: {m}");
            break;
        }
    }
}

fn event_type(m: &J) -> Option<&str> {
    (m["method"] == "event").then(|| m["params"]["type"].as_str()).flatten()
}

#[tokio::test]
async fn forwarded_approval_reports_blocked_status_while_open_and_clears_on_answer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([
                {"tool_calls": [{"name": "bash", "arguments": {"command": "echo ok", "sandbox_permissions": "all", "justification": "test"}}]},
                {"text": "done"}
            ]);
            let host = start_host(dir.path(), script).await;
            let sid = session_id(&host).await;
            let (client, server) = tokio::io::duplex(1 << 20);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            initialize(&mut cr, &mut cw, 1, json!({ "approvals": true })).await;
            subscribe_wait_events(&mut cr, &mut cw, 2, &sid).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"agent.prompt","params":{"session_id":sid,"input":"go"}}),
            )
            .await;

            let mut before_request = Vec::new();
            let ask = loop {
                let m = rpc_read(&mut cr).await;
                if m["method"] == methods::APPROVAL_REQUEST {
                    break m;
                }
                before_request.push(m);
            };
            let wait_started = before_request
                .iter()
                .find(|m| event_type(m) == Some("ui/wait-started"))
                .unwrap_or_else(|| panic!("expected ui/wait-started before approval.request: {before_request:?}"));
            let wait_id = wait_started["params"]["data"]["wait_id"].as_i64().expect("wait_id must be integer");
            assert!(wait_id < 0, "host wait_id must be negative to avoid Lua id collision: {wait_started}");
            assert_eq!(wait_started["params"]["data"]["kind"], "approval", "{wait_started}");
            assert_eq!(wait_started["params"]["data"]["title"], "Allow bash?", "{wait_started}");
            assert!(
                before_request.iter().any(|m| {
                    event_type(m) == Some("status/changed")
                        && m["params"]["data"]["state"] == "blocked"
                        && m["params"]["data"]["message"] == "waiting: Allow bash?"
                }),
                "expected blocked status/changed with waiting message before approval.request: {before_request:?}"
            );
            assert!(
                !before_request.iter().any(|m| event_type(m) == Some("interaction/requested")),
                "approvals must not emit interaction/requested: {before_request:?}"
            );

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":ask["id"],"result":{"decision":"allow"}})).await;

            let mut after_answer = Vec::new();
            loop {
                let m = rpc_read(&mut cr).await;
                let done = event_type(&m) == Some("turn/completed");
                after_answer.push(m);
                if done {
                    break;
                }
            }
            let wait_completed = after_answer
                .iter()
                .find(|m| event_type(m) == Some("ui/wait-completed"))
                .unwrap_or_else(|| panic!("expected ui/wait-completed after answer: {after_answer:?}"));
            assert_eq!(wait_completed["params"]["data"]["wait_id"], wait_id, "{wait_completed}");
            assert!(
                after_answer
                    .iter()
                    .any(|m| event_type(m) == Some("status/changed") && m["params"]["data"]["state"] != "blocked"),
                "expected non-blocked status/changed after answer: {after_answer:?}"
            );
            assert!(
                !after_answer.iter().any(|m| event_type(m) == Some("interaction/resolved")),
                "approvals must not emit interaction/resolved: {after_answer:?}"
            );

            drop((cw, cr));
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn forwarded_approval_clears_blocked_status_on_cancelled_turn() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([
                {"tool_calls": [{"name": "bash", "arguments": {"command": "echo never", "sandbox_permissions": "all", "justification": "test"}}]},
                {"text": "done"}
            ]);
            let host = start_host(dir.path(), script).await;
            let sid = session_id(&host).await;
            let (client, server) = tokio::io::duplex(1 << 20);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            initialize(&mut cr, &mut cw, 1, json!({ "approvals": true })).await;
            subscribe_wait_events(&mut cr, &mut cw, 2, &sid).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"agent.prompt","params":{"session_id":sid,"input":"go"}}),
            )
            .await;

            let mut before_request = Vec::new();
            loop {
                let m = rpc_read(&mut cr).await;
                if m["method"] == methods::APPROVAL_REQUEST {
                    break;
                }
                before_request.push(m);
            }
            let wait_started = before_request
                .iter()
                .find(|m| event_type(m) == Some("ui/wait-started"))
                .expect("expected ui/wait-started before approval.request");
            let wait_id = wait_started["params"]["data"]["wait_id"].as_i64().unwrap();
            assert!(
                before_request.iter().any(|m| {
                    event_type(m) == Some("status/changed")
                        && m["params"]["data"]["state"] == "blocked"
                        && m["params"]["data"]["message"] == "waiting: Allow bash?"
                }),
                "expected blocked status while approval is open: {before_request:?}"
            );

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"agent.cancel","params":{"session_id":sid}}))
                .await;

            let mut after_cancel = Vec::new();
            loop {
                let m = rpc_read(&mut cr).await;
                let done = event_type(&m) == Some("turn/completed");
                after_cancel.push(m);
                if done {
                    break;
                }
            }
            let wait_completed = after_cancel
                .iter()
                .find(|m| event_type(m) == Some("ui/wait-completed"))
                .unwrap_or_else(|| panic!("expected ui/wait-completed after cancel: {after_cancel:?}"));
            assert_eq!(wait_completed["params"]["data"]["wait_id"], wait_id, "{wait_completed}");
            assert!(
                after_cancel
                    .iter()
                    .any(|m| event_type(m) == Some("status/changed") && m["params"]["data"]["state"] != "blocked"),
                "expected non-blocked status/changed after cancelled turn: {after_cancel:?}"
            );

            drop((cw, cr));
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn forwarded_approval_keeps_one_wait_across_disconnect_and_reattach() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([
                {"tool_calls": [{"name": "bash", "arguments": {"command": "echo reattached", "sandbox_permissions": "all", "justification": "test"}}]},
                {"text": "done"}
            ]);
            let host = start_host(dir.path(), script).await;
            let sid = session_id(&host).await;
            let mut wait_cursor = host
                .kernel
                .open_cursor(Arc::new(|name| Some(matches!(name, "ui/wait-started" | "ui/wait-completed"))));
            let rpc = RpcRuntime::from_host(&host).await;
            rpc.set_approval_reconnect_grace(Duration::from_secs(5));

            let (c_primary, s_primary) = tokio::io::duplex(1 << 20);
            let (sr_p, sw_p) = tokio::io::split(s_primary);
            let primary_task = tokio::task::spawn_local(serve::serve_inner(
                rpc.clone(),
                sr_p,
                sw_p,
                Principal::Owner,
                true,
                None,
                std::future::pending(),
            ));
            let (cr_p, mut cw_p) = tokio::io::split(c_primary);
            let mut cr_p = BufReader::new(cr_p);
            initialize(&mut cr_p, &mut cw_p, 1, json!({ "approvals": false })).await;
            subscribe_wait_events(&mut cr_p, &mut cw_p, 2, &sid).await;

            let (c1, s1) = tokio::io::duplex(1 << 20);
            let (sr1, sw1) = tokio::io::split(s1);
            let task1 = tokio::task::spawn_local(serve::serve_inner(
                rpc.clone(),
                sr1,
                sw1,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr1, mut cw1) = tokio::io::split(c1);
            let mut cr1 = BufReader::new(cr1);
            initialize(&mut cr1, &mut cw1, 10, json!({ "approvals": true })).await;

            rpc_send(
                &mut cw_p,
                json!({"jsonrpc":"2.0","id":3,"method":"agent.prompt","params":{"session_id":sid,"input":"go"}}),
            )
            .await;
            loop {
                if rpc_read(&mut cr1).await["method"] == methods::APPROVAL_REQUEST {
                    break;
                }
            }
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();

            let (c2, s2) = tokio::io::duplex(1 << 20);
            let (sr2, sw2) = tokio::io::split(s2);
            let task2 = tokio::task::spawn_local(serve::serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            initialize(&mut cr2, &mut cw2, 20, json!({ "approvals": true })).await;
            let resent = loop {
                let m = rpc_read(&mut cr2).await;
                if m["method"] == methods::APPROVAL_REQUEST {
                    break m;
                }
            };
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":resent["id"],"result":{"decision":"allow"}})).await;
            loop {
                if event_type(&rpc_read(&mut cr_p).await) == Some("turn/completed") {
                    break;
                }
            }

            let mut starts = Vec::new();
            let mut ends = Vec::new();
            while let Ok(Some(rec)) = wait_cursor.try_recv() {
                if let mare_kernel::CursorRecord::Event { event, .. } = rec {
                    match event.name.as_str() {
                        "ui/wait-started" => starts.push(event.payload),
                        "ui/wait-completed" => ends.push(event.payload),
                        _ => {}
                    }
                }
            }
            assert_eq!(starts.len(), 1, "expected exactly one ui/wait-started across reattach: {starts:?}");
            assert_eq!(ends.len(), 1, "expected exactly one ui/wait-completed across reattach: {ends:?}");
            assert_eq!(starts[0]["wait_id"], ends[0]["wait_id"], "matching wait_id required");
            assert!(starts[0]["wait_id"].as_i64().unwrap() < 0, "host wait_id must be negative: {:?}", starts[0]);

            drop((cw2, cr2, cw_p, cr_p));
            task2.abort();
            primary_task.abort();
            let _ = task2.await;
            let _ = primary_task.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn forwarded_network_approval_reports_blocked_status_and_clears_on_answer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = start_host(dir.path(), json!([])).await;
            let sid = session_id(&host).await;
            let (client, server) = tokio::io::duplex(1 << 20);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            initialize(&mut cr, &mut cw, 1, json!({ "approvals": true })).await;
            subscribe_wait_events(&mut cr, &mut cw, 2, &sid).await;

            let net_host = host.clone();
            let net_task = tokio::task::spawn_local(async move {
                let lua = net_host.lua();
                let req = lua.create_table().unwrap();
                req.set("host", "example.com").unwrap();
                req.set("port", 443).unwrap();
                let mut args = MultiValue::new();
                args.push_back(Value::Table(req));
                net_host.kernel.policy("net/approval-host", args).await.unwrap()
            });

            let mut before_request = Vec::new();
            let ask = loop {
                let m = rpc_read(&mut cr).await;
                if m["method"] == methods::APPROVAL_REQUEST {
                    break m;
                }
                before_request.push(m);
            };
            assert!(
                before_request.iter().any(|m| {
                    event_type(m) == Some("status/changed")
                        && m["params"]["data"]["state"] == "blocked"
                        && m["params"]["data"]["message"] == "waiting: Allow network example.com:443?"
                }),
                "expected blocked status for network approval: {before_request:?}"
            );
            let wait_id = before_request
                .iter()
                .find(|m| event_type(m) == Some("ui/wait-started"))
                .expect("expected ui/wait-started")["params"]["data"]["wait_id"]
                .as_i64()
                .unwrap();

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":ask["id"],"result":{"decision":"allow"}})).await;
            let _ = net_task.await.unwrap();

            let mut saw_completed = false;
            let mut saw_unblocked = false;
            while !(saw_completed && saw_unblocked) {
                let m = rpc_read(&mut cr).await;
                if event_type(&m) == Some("ui/wait-completed") && m["params"]["data"]["wait_id"] == wait_id {
                    saw_completed = true;
                } else if event_type(&m) == Some("status/changed") && m["params"]["data"]["state"] != "blocked" {
                    saw_unblocked = true;
                }
            }

            drop((cw, cr));
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn forwarded_mcp_elicitation_reports_blocked_status_and_clears_on_answer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = start_host(dir.path(), json!([])).await;
            let sid = session_id(&host).await;
            let (client, server) = tokio::io::duplex(1 << 20);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            initialize(&mut cr, &mut cw, 1, json!({ "elicitation": true })).await;
            subscribe_wait_events(&mut cr, &mut cw, 2, &sid).await;

            let elicit_host = host.clone();
            let elicit_task = tokio::task::spawn_local(async move {
                elicit_host
                    .bail_json(
                        "mcp/elicit",
                        json!({
                            "server": "demo-mcp",
                            "id": 7,
                            "params": { "mode": "form", "message": "enter code" }
                        }),
                    )
                    .await
            });

            let mut before_request = Vec::new();
            let ask = loop {
                let m = rpc_read(&mut cr).await;
                if m["method"] == methods::MCP_ELICITATION {
                    break m;
                }
                before_request.push(m);
            };
            assert!(
                before_request.iter().any(|m| {
                    event_type(m) == Some("status/changed")
                        && m["params"]["data"]["state"] == "blocked"
                        && m["params"]["data"]["message"] == "waiting: MCP demo-mcp asks for input"
                }),
                "expected blocked status for mcp.elicitation: {before_request:?}"
            );
            let wait_id = before_request
                .iter()
                .find(|m| event_type(m) == Some("ui/wait-started"))
                .expect("expected ui/wait-started")["params"]["data"]["wait_id"]
                .as_i64()
                .unwrap();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": ask["id"],
                    "result": { "action": "accept", "content": { "code": "42" } }
                }),
            )
            .await;
            let answer = elicit_task.await.unwrap().expect("mcp/elicit bail answer");
            assert_eq!(answer["action"], "accept");

            let mut saw_completed = false;
            let mut saw_unblocked = false;
            while !(saw_completed && saw_unblocked) {
                let m = rpc_read(&mut cr).await;
                if event_type(&m) == Some("ui/wait-completed") && m["params"]["data"]["wait_id"] == wait_id {
                    saw_completed = true;
                } else if event_type(&m) == Some("status/changed") && m["params"]["data"]["state"] != "blocked" {
                    saw_unblocked = true;
                }
            }

            drop((cw, cr));
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}
