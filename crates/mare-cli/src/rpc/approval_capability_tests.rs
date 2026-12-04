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
        config: json!({
            "model": "faux/echo",
            "plugins": {
                "permissions": { "preset": "read-only" },
                "provider-faux": { "script_json": script.to_string() }
            }
        }),
        load_init: false,
        project_trusted: false,
        args: json!({"no_session": true}),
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
    tokio::time::timeout(Duration::from_secs(30), cr.read_line(&mut line))
        .await
        .unwrap_or_else(|_| panic!("no message while waiting for {stage}"))
        .unwrap();
    serde_json::from_str(&line).unwrap()
}

async fn initialize(cr: &mut Reader, cw: &mut Writer, id: u64, approvals: bool) {
    rpc_send(
        cw,
        json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"approvals":approvals}}}),
    )
    .await;
    let answer = loop {
        let m = next(cr, "the initialize response").await;
        if m["id"] == id {
            break m;
        }
    };
    assert!(answer["error"].is_null() && !answer["result"].is_null(), "initialize was refused: {answer}");
}

async fn set_capabilities(cr: &mut Reader, cw: &mut Writer, id: u64, approvals: bool) {
    rpc_send(
        cw,
        json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":"connection.set_capabilities",
            "params":{"capabilities":{"callbacks":false,"ui":false,"approvals":approvals,"elicitation":false}}
        }),
    )
    .await;
    let answer = loop {
        let m = next(cr, "the connection.set_capabilities response").await;
        if m["id"] == id {
            break m;
        }
    };
    assert!(
        answer["error"].is_null() && !answer["result"].is_null(),
        "connection.set_capabilities was refused: {answer}"
    );
}

/// The host-side voters the approvals capability registers, per point.
fn approval_voters(host: &Host) -> [usize; 2] {
    ["tool/approval-host", "net/approval-host"].map(|point| host.kernel.voter_count(point))
}

fn is_turn_end(m: &J) -> bool {
    m["method"] == "event" && m["params"]["type"] == "turn/completed"
}

#[tokio::test]
async fn approvals_turned_on_twice_ask_the_host_once() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let (host, server_task, mut cr, mut cw) = start(dir.path(), json!([turn("ran"), {"text": "done"}])).await;
            let before = approval_voters(&host);
            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();
            initialize(&mut cr, &mut cw, 1, true).await;
            set_capabilities(&mut cr, &mut cw, 2, true).await;
            assert_eq!(
                approval_voters(&host),
                [before[0] + 1, before[1] + 1],
                "connection.set_capabilities approvals=true must keep one voter per point"
            );
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"agent.prompt","params":{"session_id":sid,"input":"go"}}),
            )
            .await;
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
            let before = approval_voters(&host);
            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();
            initialize(&mut cr, &mut cw, 1, true).await;
            assert_eq!(
                approval_voters(&host),
                [before[0] + 1, before[1] + 1],
                "approvals=true must register one voter per point"
            );
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"agent.prompt","params":{"session_id":sid,"input":"go"}}),
            )
            .await;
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
                json!({
                    "jsonrpc":"2.0",
                    "id":3,
                    "method":"connection.set_capabilities",
                    "params":{"capabilities":{"callbacks":false,"ui":false,"approvals":false,"elicitation":false}}
                }),
            )
            .await;
            let mut cancelled = false;
            loop {
                let m = next(&mut cr, "the end of the approval pending when approvals were withdrawn").await;
                assert_ne!(m["method"], "approval.request", "asked again after approvals were withdrawn: {m}");
                cancelled |= m["method"] == "$/cancel_request" && m["params"]["id"] == ask["id"];
                if is_turn_end(&m) {
                    break;
                }
            }
            assert!(cancelled, "the pending approval.request was not cancelled");
            // the voters themselves are gone, the connection still open (a left-over voter would
            // answer `unavailable` on its own and satisfy everything above; check the registration,
            // not only the outcome)
            assert_eq!(approval_voters(&host), before, "approvals=false left the host's approval voters registered");

            // and the next approval is decided without asking the host
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"agent.prompt","params":{"session_id":sid,"input":"again"}}),
            )
            .await;
            let mut decided = false;
            loop {
                let m = next(&mut cr, "the second turn's end").await;
                assert_ne!(m["method"], "approval.request", "asked after approvals were withdrawn: {m}");
                decided |= m["method"] == "event" && m["params"]["type"] == "approval/resolved";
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

#[tokio::test]
async fn answerer_lease_replacement_revokes_previous_answerer_and_transfers_pending_approval() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([turn("first"), {"text": "done"}, turn("second"), {"text": "done"}]);
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": script.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let before = approval_voters(&host);
            let rpc = RpcRuntime::from_host(&host).await;
            let (c1, s1) = tokio::io::duplex(1 << 20);
            let (sr1, sw1) = tokio::io::split(s1);
            let task1 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr1,
                sw1,
                Principal::Owner { remote_admin: true },
                true,
                None,
                std::future::pending(),
            ));
            let (cr1, mut cw1) = tokio::io::split(c1);
            let mut cr1 = BufReader::new(cr1);

            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();
            initialize(&mut cr1, &mut cw1, 1, true).await;
            assert_eq!(approval_voters(&host), [before[0] + 1, before[1] + 1]);

            // Turn 1 asks conn1 for approval and waits on conn1's response.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"agent.prompt","params":{"session_id":sid,"input":"go"}}),
            )
            .await;
            let ask1 = loop {
                let m = next(&mut cr1, "conn1 approval.request").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };

            // Connect a second owner connection with approvals enabled while ask1 is still pending.
            let (client2, server2) = tokio::io::duplex(1 << 20);
            let (sr2, sw2) = tokio::io::split(server2);
            let task2 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr2, mut cw2) = tokio::io::split(client2);
            let mut cr2 = BufReader::new(cr2);
            initialize(&mut cr2, &mut cw2, 10, true).await;

            // Old answerer's pending request MUST be cancelled on conn1, and host does not double-register voters.
            let mut cancelled_on_1 = false;
            while !cancelled_on_1 {
                let m = next(&mut cr1, "conn1 $/cancel_request on takeover").await;
                cancelled_on_1 |= m["method"] == "$/cancel_request" && m["params"]["id"] == ask1["id"];
            }
            assert!(cancelled_on_1, "replacing the answerer must cancel conn1's pending approval.request");
            assert_eq!(
                approval_voters(&host),
                [before[0] + 1, before[1] + 1],
                "replacing answerer must keep exactly one set of host approval voters"
            );
            assert!(!dir.path().join("first").exists(), "pending command must not run before conn2 decides");

            // The pending approval is re-offered cleanly to conn2.
            let ask1_handover = loop {
                let m = next(&mut cr2, "handover approval.request on conn2").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":ask1_handover["id"],"result":{"decision":"allow"}})).await;
            loop {
                let m = next(&mut cr2, "turn 1 end on conn2").await;
                if is_turn_end(&m) {
                    break;
                }
            }
            assert!(dir.path().join("first").exists(), "approved handover approval must run first command");

            // Subsequent approvals continue going to conn2, not conn1.
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":11,"method":"agent.prompt","params":{"session_id":sid,"input":"second"}}),
            )
            .await;
            let mut asked_on_2 = 0;
            let mut wait_sent = false;
            loop {
                let m = next(&mut cr2, "conn2 approval.request and turn2 response").await;
                if m["id"] == 11 && !wait_sent {
                    assert!(m["error"].is_null(), "{m}");
                    let tid = m["result"]["turn_id"].as_str().unwrap();
                    rpc_send(
                        &mut cw2,
                        json!({"jsonrpc":"2.0","id":12,"method":"agent.wait","params":{"session_id":sid,"turn_id":tid}}),
                    )
                    .await;
                    wait_sent = true;
                    continue;
                }
                if m["method"] == "approval.request" {
                    asked_on_2 += 1;
                    rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":m["id"],"result":{"decision":"allow"}})).await;
                }
                if m["id"] == 12 {
                    break;
                }
            }
            assert_eq!(asked_on_2, 1, "new answerer conn2 must receive subsequent approval.request");
            assert!(dir.path().join("second").exists(), "approved second command must run");

            drop(cw1);
            drop(cw2);
            task1.abort();
            task2.abort();
            let _ = task1.await;
            let _ = task2.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn approval_request_taken_over_during_flush_events_transfers_without_sending_to_revoked_conn() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([turn("first"), {"text": "done"}, turn("second"), {"text": "done"}]);
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": script.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let rpc = RpcRuntime::from_host(&host).await;
            let (c1, s1) = tokio::io::duplex(1 << 20);
            let (sr1, sw1) = tokio::io::split(s1);
            let task1 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr1,
                sw1,
                Principal::Owner { remote_admin: true },
                true,
                None,
                std::future::pending(),
            ));
            let (cr1, mut cw1) = tokio::io::split(c1);
            let mut cr1 = BufReader::new(cr1);
            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();
            initialize(&mut cr1, &mut cw1, 1, true).await;

            struct BarrierReset;
            impl Drop for BarrierReset {
                fn drop(&mut self) {
                    super::forward_approvals::tests::clear_flush_gate();
                }
            }
            let _reset = BarrierReset;
            let (barrier_entered, barrier_release) = super::forward_approvals::tests::arm_flush_gate();

            // Trigger prompt on conn1; conn1 suspends inside flush_events().await after the pre-await check.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"agent.prompt","params":{"session_id":sid,"input":"go"}}),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), barrier_entered)
                .await
                .expect("conn1 must pause inside flush_events()")
                .unwrap();

            // Connect conn2 (Owner) and take over AnswererSlot while conn1 is inside flush_events().await.
            let (client2, server2) = tokio::io::duplex(1 << 20);
            let (sr2, sw2) = tokio::io::split(server2);
            let task2 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr2, mut cw2) = tokio::io::split(client2);
            let mut cr2 = BufReader::new(cr2);
            initialize(&mut cr2, &mut cw2, 10, true).await;

            // Release conn1's flush_events() now that conn1 is no longer Answerer.
            let _ = barrier_release.send(());

            // The pending approval is handed over cleanly to conn2 (never sent to revoked conn1).
            let ask1_handover = loop {
                let m = next(&mut cr2, "conn2 transferred approval.request after flush_events takeover").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            assert!(!dir.path().join("first").exists(), "first command must wait for conn2 approval");
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":ask1_handover["id"],"result":{"decision":"allow"}})).await;

            // Drain conn1 through turn end: it must NEVER receive an approval.request after losing Answerer.
            let mut saw_approval_on_1 = false;
            loop {
                let m = next(&mut cr1, "conn1 turn1 end without approval.request").await;
                if m["method"] == "approval.request" {
                    saw_approval_on_1 = true;
                }
                if is_turn_end(&m) {
                    break;
                }
            }
            assert!(!saw_approval_on_1, "revoked conn1 must not receive approval.request after flush_events()");
            assert!(dir.path().join("first").exists(), "approved handover command must run");

            // New owner conn2 still handles subsequent approvals normally.
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":11,"method":"agent.prompt","params":{"session_id":sid,"input":"second"}}),
            )
            .await;
            let mut asked_on_2 = 0;
            let mut wait_sent = false;
            loop {
                let m = next(&mut cr2, "conn2 approval.request and turn2 response").await;
                if m["id"] == 11 && !wait_sent {
                    assert!(m["error"].is_null(), "{m}");
                    let tid = m["result"]["turn_id"].as_str().unwrap();
                    rpc_send(
                        &mut cw2,
                        json!({"jsonrpc":"2.0","id":12,"method":"agent.wait","params":{"session_id":sid,"turn_id":tid}}),
                    )
                    .await;
                    wait_sent = true;
                    continue;
                }
                if m["method"] == "approval.request" {
                    asked_on_2 += 1;
                    rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":m["id"],"result":{"decision":"allow"}})).await;
                }
                if m["id"] == 12 {
                    break;
                }
            }
            assert_eq!(asked_on_2, 1);
            assert!(dir.path().join("second").exists());

            drop(cw1);
            drop(cw2);
            task1.abort();
            task2.abort();
            let _ = task1.await;
            let _ = task2.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn answerer_disconnect_fails_pending_approval_closed_without_transferring_to_other_owner() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([turn("first"), {"text": "done"}]);
            let (host, task_primary, mut cr_primary, mut cw_primary) = start(dir.path(), script).await;

            // Secondary Owner (owns_process_lifecycle = false) acquires AnswererSlot while primary stays
            // connected as an idle Owner without approvals.
            initialize(&mut cr_primary, &mut cw_primary, 1, false).await;

            let (client_ans, server_ans) = tokio::io::duplex(1 << 20);
            let (sr_ans, sw_ans) = tokio::io::split(server_ans);
            let task_ans = tokio::task::spawn_local(super::serve::serve_inner(
                RpcRuntime::from_host(&host).await,
                sr_ans,
                sw_ans,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr_ans, mut cw_ans) = tokio::io::split(client_ans);
            let mut cr_ans = BufReader::new(cr_ans);
            initialize(&mut cr_ans, &mut cw_ans, 10, true).await;
            assert!(host.answerer.holder().is_some());

            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();
            // Start a turn on primary; approval.request lands on secondary Answerer.
            rpc_send(
                &mut cw_primary,
                json!({"jsonrpc":"2.0","id":2,"method":"agent.prompt","params":{"session_id":sid,"input":"go"}}),
            )
            .await;
            let ask = loop {
                let m = next(&mut cr_ans, "answerer approval.request").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            assert!(ask["id"].is_number() || ask["id"].is_string());

            // Disconnect the Answerer abruptly without answering; primary stays connected.
            drop(cw_ans);
            drop(cr_ans);
            tokio::time::timeout(Duration::from_secs(2), task_ans)
                .await
                .expect("secondary owner task should shut down promptly")
                .unwrap();

            // Primary Owner stays connected, does NOT silently inherit the pending approval, and
            // observes the turn finish fail-closed with AnswererSlot released.
            let mut primary_saw_approval = false;
            loop {
                let m = next(&mut cr_primary, "primary turn end after answerer disconnect").await;
                if m["method"] == "approval.request" {
                    primary_saw_approval = true;
                }
                if is_turn_end(&m) {
                    break;
                }
            }
            assert!(!primary_saw_approval, "pending approval must not silently transfer to another connected Owner");
            assert!(host.answerer.holder().is_none(), "disconnected answerer must release AnswererSlot");
            assert!(!dir.path().join("first").exists(), "disconnected answerer must deny pending command");

            drop(cw_primary);
            task_primary.abort();
            let _ = task_primary.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn peer_initialize_cannot_preempt_or_interfere_with_owner_answerer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([turn("first"), {"text": "done"}]);
            let (host, task_owner, mut cr_owner, mut cw_owner) = start(dir.path(), script).await;
            initialize(&mut cr_owner, &mut cw_owner, 1, true).await;
            let holder_before = host.answerer.holder().expect("owner holds AnswererSlot");

            // Connect a Peer and try to claim ui/approvals/elicitation capabilities.
            let (client_peer, server_peer) = tokio::io::duplex(1 << 20);
            let (sr_peer, sw_peer) = tokio::io::split(server_peer);
            let task_peer = tokio::task::spawn_local(serve_peer(host.clone(), sr_peer, sw_peer, None));
            let (cr_peer, mut cw_peer) = tokio::io::split(client_peer);
            let mut cr_peer = BufReader::new(cr_peer);
            rpc_send(
                &mut cw_peer,
                json!({
                    "jsonrpc": "2.0",
                    "id": 99,
                    "method": "initialize",
                    "params": {"protocol_version": "3.0", "capabilities": {"ui": true, "approvals": true, "elicitation": true}}
                }),
            )
            .await;
            let peer_init = loop {
                let m = next(&mut cr_peer, "peer initialize response").await;
                if m["id"] == 99 {
                    break m;
                }
            };
            let caps = &peer_init["result"]["capabilities"]["callbacks"];
            assert_eq!(caps["ui"], false);
            assert_eq!(caps["approvals"], false);
            assert_eq!(caps["elicitation"], false);
            assert_eq!(host.answerer.holder(), Some(holder_before), "Peer initialize must not touch AnswererSlot");

            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();
            // Owner still receives and approves the prompt's approval.request.
            rpc_send(
                &mut cw_owner,
                json!({"jsonrpc":"2.0","id":2,"method":"agent.prompt","params":{"session_id":sid,"input":"go"}}),
            )
            .await;
            let mut wait_sent = false;
            loop {
                let m = next(&mut cr_owner, "owner approval and turn end").await;
                if m["id"] == 2 && !wait_sent {
                    assert!(m["error"].is_null(), "{m}");
                    let tid = m["result"]["turn_id"].as_str().unwrap();
                    rpc_send(
                        &mut cw_owner,
                        json!({"jsonrpc":"2.0","id":3,"method":"agent.wait","params":{"session_id":sid,"turn_id":tid}}),
                    )
                    .await;
                    wait_sent = true;
                    continue;
                }
                if m["method"] == "approval.request" {
                    rpc_send(&mut cw_owner, json!({"jsonrpc":"2.0","id":m["id"],"result":{"decision":"allow"}})).await;
                }
                if m["id"] == 3 {
                    break;
                }
            }
            assert!(dir.path().join("first").exists());

            drop(cw_peer);
            drop(cw_owner);
            task_peer.abort();
            task_owner.abort();
            let _ = task_peer.await;
            let _ = task_owner.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_set_capabilities_withdraws_then_reenables_safely() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([turn("first"), {"text": "done"}, turn("second"), {"text": "done"}]);
            let (host, server_task, mut cr, mut cw) = start(dir.path(), script).await;
            let before = approval_voters(&host);
            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();
            initialize(&mut cr, &mut cw, 1, true).await;

            // Partial capabilities object is strictly rejected (-32602).
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"connection.set_capabilities","params":{"capabilities":{"approvals":false}}}),
            )
            .await;
            let partial_err = loop {
                let m = next(&mut cr, "partial set_capabilities error").await;
                if m["id"] == 10 {
                    break m;
                }
            };
            assert_eq!(partial_err["error"]["code"], -32602, "{partial_err}");

            // Trigger an in-flight approval, withdraw approvals via connection.set_capabilities.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"agent.prompt","params":{"session_id":sid,"input":"go"}}),
            )
            .await;
            let ask = loop {
                let m = next(&mut cr, "approval.request").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0",
                    "id":3,
                    "method":"connection.set_capabilities",
                    "params":{"capabilities":{"callbacks":false,"ui":false,"approvals":false,"elicitation":false}}
                }),
            )
            .await;
            let (mut got_reply, mut turn_ended) = (false, false);
            while !(got_reply && turn_ended) {
                let m = next(&mut cr, "turn completion and set_capabilities reply after approvals revocation").await;
                assert_ne!(m["method"], "approval.request", "unexpected second ask for {ask:?}: {m}");
                if m["id"] == 3 {
                    assert!(
                        m["error"].is_null() && !m["result"].is_null(),
                        "connection.set_capabilities was refused: {m}"
                    );
                    got_reply = true;
                }
                if is_turn_end(&m) {
                    turn_ended = true;
                }
            }
            assert!(!dir.path().join("first").exists(), "revoked approvals must deny first command");

            // A late allow reply to the withdrawn ask must never revive or run the command, even after re-enabling.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":ask["id"],"result":{"decision":"allow"}})).await;
            tokio::task::yield_now().await;

            // Re-enable approvals safely via connection.set_capabilities without duplicate voters.
            set_capabilities(&mut cr, &mut cw, 4, true).await;
            assert_eq!(approval_voters(&host), [before[0] + 1, before[1] + 1]);
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"agent.prompt","params":{"session_id":sid,"input":"go2"}}),
            )
            .await;
            loop {
                let m = next(&mut cr, "second approved turn").await;
                if m["method"] == "approval.request" {
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":m["id"],"result":{"decision":"allow"}})).await;
                }
                if is_turn_end(&m) {
                    break;
                }
            }
            assert!(!dir.path().join("first").exists(), "late allow after revocation must never execute first command");
            assert!(dir.path().join("second").exists(), "re-enabled approvals must execute approved command");

            drop(cw);
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn peer_capabilities_cannot_steal_answerer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let (host, task_owner, mut cr_owner, mut cw_owner) = start(dir.path(), json!([])).await;
            initialize(&mut cr_owner, &mut cw_owner, 1, true).await;
            let holder_before = host.answerer.holder().expect("owner holds AnswererSlot");

            let (client_peer, server_peer) = tokio::io::duplex(1 << 20);
            let (sr_peer, sw_peer) = tokio::io::split(server_peer);
            let task_peer = tokio::task::spawn_local(serve_peer(host.clone(), sr_peer, sw_peer, None));
            let (cr_peer, mut cw_peer) = tokio::io::split(client_peer);
            let mut cr_peer = BufReader::new(cr_peer);

            rpc_send(
                &mut cw_peer,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0"}}),
            )
            .await;
            loop {
                if next(&mut cr_peer, "peer init").await["id"] == 1 {
                    break;
                }
            }
            rpc_send(
                &mut cw_peer,
                json!({
                    "jsonrpc":"2.0",
                    "id":2,
                    "method":"connection.set_capabilities",
                    "params":{"capabilities":{"callbacks":true,"ui":true,"approvals":true,"elicitation":true}}
                }),
            )
            .await;
            let set_res = loop {
                let m = next(&mut cr_peer, "peer set_capabilities").await;
                if m["id"] == 2 {
                    break m;
                }
            };
            let caps = &set_res["result"]["capabilities"];
            assert_eq!(caps["ui"], false, "{set_res}");
            assert_eq!(caps["approvals"], false, "{set_res}");
            assert_eq!(caps["elicitation"], false, "{set_res}");
            assert_eq!(
                host.answerer.holder(),
                Some(holder_before),
                "peer set_capabilities must not steal AnswererSlot"
            );

            drop(cw_peer);
            drop(cw_owner);
            task_peer.abort();
            task_owner.abort();
            let _ = task_peer.await;
            let _ = task_owner.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn ui_attach_on_second_session_preserves_pending_approval_on_first_session() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir1 = tempfile::tempdir().unwrap();
            let dir2 = tempfile::tempdir().unwrap();
            let script = json!([turn("ran_after_attach"), { "text": "done" }]);
            let opts1 = mare_host::HostOptions {
                cwd: dir1.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": script.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let opts2 = mare_host::HostOptions {
                cwd: dir2.path().to_owned(),
                config: json!({ "model": "faux/echo", "plugins": { "permissions": { "preset": "read-only" } } }),
                ..opts1.clone()
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts1.clone()).await.unwrap();
            let rt2 = manager.create_session(opts2).await.unwrap();
            let s1 = rt1.session_id.clone();
            let s2 = rt2.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts1, rt1.host.clone(), Some(s1.clone()), false);

            let (client, server) = tokio::io::duplex(1 << 20);
            let (sr, sw) = tokio::io::split(server);
            let task = tokio::task::spawn_local(serve_manager(rpc.clone(), sr, sw, true, None, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocol_version": "3.0",
                        "capabilities": { "ui": true, "approvals": true }
                    }
                }),
            )
            .await;
            let init = loop {
                let m = next(&mut cr, "initialize reply").await;
                if m["id"] == 1 {
                    break m;
                }
            };
            assert!(init["error"].is_null(), "{init}");

            // Start a prompt on s1 that triggers a tool approval.request.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "agent.prompt",
                    "params": { "session_id": s1, "input": "go" }
                }),
            )
            .await;
            let mut turn_id = None;
            let ask = loop {
                let m = next(&mut cr, "tool approval.request on s1").await;
                if m["id"] == 2 {
                    turn_id = m["result"]["turn_id"].as_str().map(str::to_string);
                }
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            assert_eq!(ask["params"]["kind"], "tool", "{ask}");
            assert_eq!(ask["params"]["session_id"], s1, "approval.request must carry session_id: {ask}");
            if let Some(tid) = turn_id.as_deref() {
                assert_eq!(ask["params"]["turn_id"], tid, "approval.request must carry active turn_id: {ask}");
            } else {
                assert!(ask["params"]["turn_id"].is_string(), "approval.request must carry turn_id: {ask}");
            }

            // While s1's approval.request is still pending, attach as responder on s2.
            // This must NOT invalidate s1's pending approval callback.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "ui.attach",
                    "params": { "session_id": s2, "responder": true }
                }),
            )
            .await;
            let attach_res = loop {
                let m = next(&mut cr, "ui.attach reply for s2").await;
                if m["id"] == 3 {
                    break m;
                }
            };
            assert!(attach_res["error"].is_null(), "{attach_res}");
            assert_eq!(attach_res["result"]["responder"], true, "{attach_res}");

            // Now approve s1's in-flight request; the decision must take effect and run the command.
            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "decision": "allow" } })).await;
            loop {
                let m = next(&mut cr, "s1 turn/completed after allow").await;
                if is_turn_end(&m) && m["params"]["session_id"] == s1 {
                    break;
                }
            }
            assert!(
                dir1.path().join("ran_after_attach").exists(),
                "approving s1 after ui.attach on s2 must execute the approved command"
            );

            // Also verify network approval.request carries session_id.
            let net_host = rt1.host.clone();
            let net_task = tokio::task::spawn_local(async move {
                let lua = net_host.lua();
                let req = lua.create_table().unwrap();
                req.set("host", "example.com").unwrap();
                req.set("port", 443).unwrap();
                req.set("reason", "network probe").unwrap();
                let mut args = mlua::MultiValue::new();
                args.push_back(mlua::Value::Table(req));
                net_host.kernel.policy("net/approval-host", args).await.unwrap()
            });
            let net_ask = loop {
                let m = next(&mut cr, "network approval.request on s1").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            assert_eq!(net_ask["params"]["kind"], "network", "{net_ask}");
            assert_eq!(
                net_ask["params"]["session_id"], s1,
                "network approval.request must carry session_id: {net_ask}"
            );
            assert_eq!(net_ask["params"]["host"], "example.com:443", "{net_ask}");
            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": net_ask["id"], "result": { "decision": "allow" } }))
                .await;
            let _ = net_task.await.unwrap();

            drop((cw, cr));
            task.abort();
            let _ = task.await;
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn session_opened_without_capable_creator_binds_local_owner_answerer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir1 = tempfile::tempdir().unwrap();
            let dir_lua = tempfile::tempdir().unwrap();
            let script = json!([turn("ran_fallback"), { "text": "done" }]);
            let base_opts = mare_host::HostOptions {
                cwd: dir1.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "webserver": { "remote_admin": false },
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": script.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(base_opts.clone()).await.unwrap();
            let s1 = rt1.session_id.clone();
            let rpc = RpcRuntime::new(manager, base_opts.clone(), rt1.host.clone(), Some(s1.clone()), false);

            // Connect local owner (can answer) and remote non-admin owner (cannot answer).
            let (local_client, local_server) = tokio::io::duplex(1 << 20);
            let (lsr, lsw) = tokio::io::split(local_server);
            let local_task =
                tokio::task::spawn_local(serve_manager(rpc.clone(), lsr, lsw, true, None, std::future::pending()));
            let (lcr, mut lcw) = tokio::io::split(local_client);
            let mut lcr = BufReader::new(lcr);
            initialize(&mut lcr, &mut lcw, 1, true).await;
            let local_holder = rt1.host.answerer.holder().expect("local owner holds s1 answerer");

            let (remote_client, remote_server) = tokio::io::duplex(1 << 20);
            let (rsr, rsw) = tokio::io::split(remote_server);
            let remote_task = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                rsr,
                rsw,
                Principal::Owner { remote_admin: false },
                true,
                None,
                std::future::pending(),
            ));
            let (rcr, mut rcw) = tokio::io::split(remote_client);
            let mut rcr = BufReader::new(rcr);
            initialize(&mut rcr, &mut rcw, 1, true).await;

            // (a) Non-admin remote owner creates a session inside the current project: creator
            // fails Op::Answerer, so the local owner declaring approvals must be bound as fallback answerer.
            rpc_send(
                &mut rcw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session.create",
                    "params": { "cwd": dir1.path().to_string_lossy() }
                }),
            )
            .await;
            let created = loop {
                let m = next(&mut rcr, "remote session.create reply").await;
                if m["id"] == 2 {
                    break m;
                }
            };
            assert!(created["error"].is_null(), "{created}");
            let s_remote = created["result"]["session_id"].as_str().unwrap().to_string();
            let rt_remote = rpc.manager.session(&s_remote).unwrap();
            assert_eq!(
                rt_remote.host.answerer.holder(),
                Some(local_holder),
                "session created by non-admin remote owner must bind local owner as fallback answerer"
            );

            // (b) Session opened with no RPC creator (Lua public API path): local owner must also be bound.
            let lua_opts = mare_host::HostOptions { cwd: dir_lua.path().to_owned(), ..base_opts };
            let rt_lua = rpc.manager.create_session(lua_opts).await.unwrap();
            let s_lua = rt_lua.session_id.clone();
            rpc.on_session_opened(&rt_lua, None, false).await;
            assert_eq!(
                rt_lua.host.answerer.holder(),
                Some(local_holder),
                "Lua-opened session (creator=None) must bind local owner as fallback answerer"
            );

            // Trigger an approval on the Lua-opened session and verify local owner receives and approves it.
            rpc_send(
                &mut lcw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "agent.prompt",
                    "params": { "session_id": s_lua, "input": "go" }
                }),
            )
            .await;
            loop {
                let m = next(&mut lcr, "approval and turn completion on Lua-opened session").await;
                if m["method"] == "approval.request" {
                    assert_eq!(m["params"]["session_id"], s_lua, "{m}");
                    rpc_send(&mut lcw, json!({ "jsonrpc": "2.0", "id": m["id"], "result": { "decision": "allow" } }))
                        .await;
                }
                if is_turn_end(&m) && m["params"]["session_id"] == s_lua {
                    break;
                }
            }
            assert!(
                dir_lua.path().join("ran_fallback").exists(),
                "local owner fallback answerer must approve tool calls on Lua-opened session"
            );

            drop((rcw, rcr));
            drop((lcw, lcr));
            remote_task.abort();
            local_task.abort();
            let _ = remote_task.await;
            let _ = local_task.await;
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn subagent_approval_forwards_origin_metadata_over_rpc() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let child_script = json!([turn("child_ran"), {"text": "child done"}]);
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": child_script.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let (client, server) = tokio::io::duplex(1 << 20);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let parent_sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();
            initialize(&mut cr, &mut cw, 1, true).await;

            // Spawn a child subagent with explicit identity metadata that triggers an approval.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "subagent.start",
                    "params": {
                        "session_id": parent_sid,
                        "prompt": "touch child_ran",
                        "name": "worker-alpha",
                        "label": "Worker Alpha",
                        "task": "Write child_ran marker",
                        "run_id": "run-42",
                        "phase": "verify"
                    }
                }),
            )
            .await;
            let started = loop {
                let m = next(&mut cr, "subagent.start reply").await;
                if m["id"] == 2 {
                    break m;
                }
            };
            assert!(started["error"].is_null(), "subagent.start failed: {started}");
            let subagent_id = started["result"]["subagent_id"].as_str().unwrap().to_string();

            let saw_origin = loop {
                let m = next(&mut cr, "child approval.request").await;
                if m["method"] == "approval.request" {
                    rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": m["id"], "result": { "decision": "allow" } }))
                        .await;
                    break Some(m["params"]["origin"].clone());
                }
            };
            let origin = saw_origin.expect("expected approval.request");
            assert_eq!(origin["subagent_id"].as_str(), Some(subagent_id.as_str()), "origin: {origin}");
            assert!(
                origin["agent_id"].as_str().is_some_and(|s| s.starts_with("agent-")),
                "origin missing agent_id: {origin}"
            );
            assert_eq!(origin["name"].as_str(), Some("worker-alpha"), "origin: {origin}");
            assert_eq!(origin["label"].as_str(), Some("Worker Alpha"), "origin: {origin}");
            assert_eq!(origin["task"].as_str(), Some("Write child_ran marker"), "origin: {origin}");
            assert_eq!(origin["run_id"].as_str(), Some("run-42"), "origin: {origin}");
            assert_eq!(origin["phase"].as_str(), Some("verify"), "origin: {origin}");
            assert_eq!(origin["parent_session_id"].as_str(), Some(parent_sid.as_str()), "origin: {origin}");
            assert!(
                origin["parent_session_epoch"]
                    .as_str()
                    .is_some_and(|s| s.starts_with(&format!("{parent_sid}#"))),
                "origin missing valid parent_session_epoch: {origin}"
            );

            rpc_send(
                &mut cw,
                json!({ "jsonrpc": "2.0", "id": 3, "method": "subagent.wait", "params": { "session_id": parent_sid, "subagent_id": subagent_id } }),
            )
            .await;
            let waited = loop {
                let m = next(&mut cr, "subagent.wait reply").await;
                if m["id"] == 3 {
                    break m;
                }
            };
            assert_eq!(waited["result"]["status"].as_str(), Some("completed"), "{waited}");
            assert!(dir.path().join("child_ran").exists(), "approved child tool must have run");

            // Normal parent-session approval must keep `origin` absent/null.
            rpc_send(
                &mut cw,
                json!({ "jsonrpc": "2.0", "id": 4, "method": "agent.prompt", "params": { "session_id": parent_sid, "input": "go parent" } }),
            )
            .await;
            let mut saw_parent_null_origin = false;
            loop {
                let m = next(&mut cr, "parent approval.request / turn end").await;
                if m["method"] == "approval.request" {
                    assert!(m["params"]["origin"].is_null(), "parent approval must not carry subagent origin: {m}");
                    saw_parent_null_origin = true;
                    rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": m["id"], "result": { "decision": "allow" } }))
                        .await;
                }
                if is_turn_end(&m) {
                    break;
                }
            }
            assert!(saw_parent_null_origin, "expected parent approval.request with null origin");

            drop((cw, cr));
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn reconnect_grace_redelivers_pending_approval_on_reattach_after_transport_drop() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([
                turn("recovered_one"),
                {"text": "first ok"},
                turn("recovered_two"),
                {"text": "second ok"}
            ]);
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": script.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let before = approval_voters(&host);
            let rpc = RpcRuntime::from_host(&host).await;
            rpc.set_approval_reconnect_grace(Duration::from_secs(3));
            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();

            let (c_primary, s_primary) = tokio::io::duplex(1 << 20);
            let (sr_p, sw_p) = tokio::io::split(s_primary);
            let task_primary = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr_p,
                sw_p,
                Principal::Owner { remote_admin: false },
                true,
                None,
                std::future::pending(),
            ));
            let (cr_p, mut cw_p) = tokio::io::split(c_primary);
            let mut cr_p = BufReader::new(cr_p);
            initialize(&mut cr_p, &mut cw_p, 1, false).await;

            // Connection 1 connects as remote web-style client (`owns_process_lifecycle = false`)
            // and receives approval 1, then drops mid-prompt (page reload simulation).
            let (c1, s1) = tokio::io::duplex(1 << 20);
            let (sr1, sw1) = tokio::io::split(s1);
            let task1 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr1,
                sw1,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr1, mut cw1) = tokio::io::split(c1);
            let mut cr1 = BufReader::new(cr1);
            initialize(&mut cr1, &mut cw1, 10, true).await;

            rpc_send(
                &mut cw_p,
                json!({"jsonrpc":"2.0","id":2,"method":"agent.prompt","params":{"session_id":sid,"input":"go 1"}}),
            )
            .await;
            let _ask1 = loop {
                let m = next(&mut cr1, "first approval.request on conn1").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };

            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(2), task1).await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(!dir.path().join("recovered_one").exists(), "pending command must not run unattended");

            // Connection 2 reconnects via `initialize(approvals=false)` then `set_capabilities(approvals=true)`.
            let (c2, s2) = tokio::io::duplex(1 << 20);
            let (sr2, sw2) = tokio::io::split(s2);
            let task2 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            initialize(&mut cr2, &mut cw2, 20, false).await;
            set_capabilities(&mut cr2, &mut cw2, 21, true).await;

            let ask1_redelivered = loop {
                let m = next(&mut cr2, "redelivered approval.request on conn2").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":ask1_redelivered["id"],"result":{"decision":"allow"}}))
                .await;
            let turn1_end = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let m = next(&mut cr_p, "turn 1 end").await;
                    if is_turn_end(&m) {
                        break m;
                    }
                }
            })
            .await
            .expect("turn 1 should finish after recovered approval");
            assert!(turn1_end["error"].is_null(), "turn 1 should succeed after recovery: {turn1_end}");
            assert!(dir.path().join("recovered_one").exists(), "approved tool must execute after reconnect");

            // Turn 2: conn2 drops while second approval is pending; conn3 reattaches directly via initialize(true).
            rpc_send(
                &mut cw_p,
                json!({"jsonrpc":"2.0","id":3,"method":"agent.prompt","params":{"session_id":sid,"input":"go 2"}}),
            )
            .await;
            let _ask2 = loop {
                let m = next(&mut cr2, "second approval.request on conn2").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(2), task2).await.unwrap().unwrap();

            let (c3, s3) = tokio::io::duplex(1 << 20);
            let (sr3, sw3) = tokio::io::split(s3);
            let task3 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr3,
                sw3,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr3, mut cw3) = tokio::io::split(c3);
            let mut cr3 = BufReader::new(cr3);
            initialize(&mut cr3, &mut cw3, 30, true).await;

            let ask2_redelivered = loop {
                let m = next(&mut cr3, "redelivered approval.request on conn3").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            rpc_send(&mut cw3, json!({"jsonrpc":"2.0","id":ask2_redelivered["id"],"result":{"decision":"allow"}}))
                .await;
            let turn2_end = loop {
                let m = next(&mut cr_p, "turn 2 end after recovered approval").await;
                if is_turn_end(&m) {
                    break m;
                }
            };
            assert!(turn2_end["error"].is_null(), "turn 2 should succeed after recovery: {turn2_end}");
            assert!(dir.path().join("recovered_two").exists());
            assert_eq!(
                approval_voters(&host),
                [before[0] + 1, before[1] + 1],
                "reattaching through relay must preserve single approval voter registration"
            );

            drop((cw3, cr3));
            tokio::time::timeout(Duration::from_secs(2), task3).await.unwrap().unwrap();
            assert_eq!(approval_voters(&host), before, "final disconnect must release relay approval voters");
            drop((cw_p, cr_p));
            task_primary.abort();
            let _ = task_primary.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn reconnect_grace_short_circuits_on_abort_and_expires_fail_closed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([
                turn("aborted_tool"),
                turn("expired_tool"),
                {"text": "done"}
            ]);
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": script.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let before = approval_voters(&host);
            let rpc = RpcRuntime::from_host(&host).await;
            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();

            let (c_primary, s_primary) = tokio::io::duplex(1 << 20);
            let (sr_p, sw_p) = tokio::io::split(s_primary);
            let task_primary = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr_p,
                sw_p,
                Principal::Owner { remote_admin: false },
                true,
                None,
                std::future::pending(),
            ));
            let (cr_p, mut cw_p) = tokio::io::split(c_primary);
            let mut cr_p = BufReader::new(cr_p);
            initialize(&mut cr_p, &mut cw_p, 1, false).await;

            // Case 1: long grace window (10s) must short-circuit promptly on `agent.abort`.
            rpc.set_approval_reconnect_grace(Duration::from_secs(10));
            let (c1, s1) = tokio::io::duplex(1 << 20);
            let (sr1, sw1) = tokio::io::split(s1);
            let task1 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr1,
                sw1,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr1, mut cw1) = tokio::io::split(c1);
            let mut cr1 = BufReader::new(cr1);
            initialize(&mut cr1, &mut cw1, 10, true).await;

            rpc_send(
                &mut cw_p,
                json!({"jsonrpc":"2.0","id":2,"method":"agent.prompt","params":{"session_id":sid,"input":"abort case"}}),
            )
            .await;
            let _ = loop {
                let m = next(&mut cr1, "approval before abort").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(2), task1).await.unwrap().unwrap();

            let abort_start = std::time::Instant::now();
            rpc_send(&mut cw_p, json!({"jsonrpc":"2.0","id":3,"method":"agent.cancel","params":{"session_id":sid}}))
                .await;
            let (saw_abort_reply, saw_turn_end) = tokio::time::timeout(Duration::from_secs(2), async {
                let (mut saw_abort_reply, mut saw_turn_end) = (false, false);
                while !(saw_abort_reply && saw_turn_end) {
                    let m = next(&mut cr_p, "abort short-circuit").await;
                    if m["id"] == 3 {
                        assert!(m["error"].is_null(), "agent.cancel error: {m}");
                        saw_abort_reply = true;
                    }
                    if is_turn_end(&m) {
                        saw_turn_end = true;
                    }
                }
                (saw_abort_reply, saw_turn_end)
            })
            .await
            .expect("agent.cancel must short-circuit reconnect grace cleanly");
            assert!(saw_abort_reply && saw_turn_end);
            assert!(abort_start.elapsed() < Duration::from_secs(2));
            assert!(!dir.path().join("aborted_tool").exists());

            // Case 2: short grace window expires fail-closed when no responder reattaches.
            rpc.set_approval_reconnect_grace(Duration::from_millis(80));
            let (c2, s2) = tokio::io::duplex(1 << 20);
            let (sr2, sw2) = tokio::io::split(s2);
            let task2 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            initialize(&mut cr2, &mut cw2, 20, true).await;

            rpc_send(
                &mut cw_p,
                json!({"jsonrpc":"2.0","id":4,"method":"agent.prompt","params":{"session_id":sid,"input":"expire case"}}),
            )
            .await;
            let _ = loop {
                let m = next(&mut cr2, "approval before expiry").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(2), task2).await.unwrap().unwrap();

            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = next(&mut cr_p, "turn end after grace expiry").await;
                    if is_turn_end(&m) {
                        break;
                    }
                }
            })
            .await
            .expect("grace expiry must settle fail-closed within timeout");
            assert!(!dir.path().join("expired_tool").exists());
            assert!(host.answerer.holder().is_none());
            assert_eq!(
                approval_voters(&host),
                before,
                "grace expiry must dispose preserved relay approval voters"
            );

            drop((cw_p, cr_p));
            task_primary.abort();
            let _ = task_primary.await;
            host.shutdown().await;
        })
        .await;
}

/// `#791`: two RPC/Web clients attaching close together (`A initialize -> B initialize -> A ui.attach
/// -> B ui.attach`, and concurrent overlapping attaches) must keep approval voters installed on the
/// final answerer instead of stripping them and auto-denying writes as "declined by the user".
#[tokio::test]
async fn concurrent_dual_tab_initialize_then_ui_attach_preserves_approval_voters() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([turn("tab_write"), {"text": "done"}, turn("race_write"), {"text": "done"}]);
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": script.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let before = approval_voters(&host);
            let rpc = RpcRuntime::from_host(&host).await;
            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();

            let spawn_tab = |rpc: &Rc<RpcRuntime>| {
                let (c, s) = tokio::io::duplex(1 << 20);
                let (sr, sw) = tokio::io::split(s);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner { remote_admin: true },
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(c);
                (task, BufReader::new(cr), cw)
            };

            let (task_a, mut cr_a, mut cw_a) = spawn_tab(&rpc);
            let (task_b, mut cr_b, mut cw_b) = spawn_tab(&rpc);

            // Exact `#791` sequence: A initialize -> B initialize -> A ui.attach -> B ui.attach.
            for (cr, cw) in [(&mut cr_a, &mut cw_a), (&mut cr_b, &mut cw_b)] {
                rpc_send(
                    cw,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": { "protocol_version": "3.0", "capabilities": { "ui": true, "approvals": true } }
                    }),
                )
                .await;
                let init = loop {
                    let m = next(cr, "tab initialize").await;
                    if m["id"] == 1 {
                        break m;
                    }
                };
                assert!(init["error"].is_null(), "{init}");
            }
            for (cr, cw) in [(&mut cr_a, &mut cw_a), (&mut cr_b, &mut cw_b)] {
                rpc_send(
                    cw,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "ui.attach",
                        "params": { "session_id": sid, "responder": true }
                    }),
                )
                .await;
                let attach = loop {
                    let m = next(cr, "tab ui.attach").await;
                    if m["id"] == 2 {
                        break m;
                    }
                };
                assert!(attach["error"].is_null(), "{attach}");
                assert_eq!(attach["result"]["responder"], true, "{attach}");
            }

            let holder = host.answerer.holder().expect("final answerer must be present");
            assert!(
                host.answerer.has_approval_voters(holder),
                "final answerer B must still have approval voters installed"
            );
            assert!(host.shell.is_responder(holder), "final answerer B must be UI responder");
            assert_eq!(
                approval_voters(&host),
                [before[0] + 1, before[1] + 1],
                "host must retain active tool/net approval voters"
            );

            // Prompt on A: approval card MUST arrive on B (not auto-denied in ~20ms).
            rpc_send(
                &mut cw_a,
                json!({"jsonrpc":"2.0","id":3,"method":"agent.prompt","params":{"session_id":sid,"input":"go 1"}}),
            )
            .await;
            let ask1 = loop {
                let m = next(&mut cr_b, "approval.request on tab B after dual attach").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };
            rpc_send(&mut cw_b, json!({"jsonrpc":"2.0","id":ask1["id"],"result":{"decision":"allow"}})).await;
            loop {
                let m = next(&mut cr_b, "turn 1 completion").await;
                if is_turn_end(&m) {
                    break;
                }
            }
            assert!(dir.path().join("tab_write").exists(), "approved write must execute after dual attach");

            // Also race concurrent `ui.attach` back-to-back between A and B.
            rpc_send(
                &mut cw_a,
                json!({"jsonrpc":"2.0","id":4,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            rpc_send(
                &mut cw_b,
                json!({"jsonrpc":"2.0","id":4,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            let (r_a, r_b) = tokio::join!(
                async {
                    loop {
                        let m = next(&mut cr_a, "concurrent attach A").await;
                        if m["id"] == 4 {
                            break m;
                        }
                    }
                },
                async {
                    loop {
                        let m = next(&mut cr_b, "concurrent attach B").await;
                        if m["id"] == 4 {
                            break m;
                        }
                    }
                }
            );
            assert!(r_a["error"].is_null() && r_b["error"].is_null());
            let winner = host.answerer.holder().expect("winner holds AnswererSlot");
            assert!(host.answerer.has_approval_voters(winner), "winner after race must keep approval voters");
            assert!(host.shell.is_responder(winner), "winner must be UI responder");
            assert_eq!(approval_voters(&host), [before[0] + 1, before[1] + 1]);

            drop((cw_a, cr_a, cw_b, cr_b));
            task_a.abort();
            task_b.abort();
            let _ = task_a.await;
            let _ = task_b.await;
            host.shutdown().await;
        })
        .await;
}

/// `#781` follow-up (2a): when Tab B opens (`initialize` + `ui.attach(responder=true)`) while an
/// `approval.request` is already pending on Tab A, Tab A receives `$/cancel_request` and loses
/// `shell.is_responder`, while Tab B receives its `ui.attach` reply BEFORE the re-offered
/// `approval.request`.
#[tokio::test]
async fn ui_attach_takeover_mid_approval_cancels_old_tab_and_redelivers_after_attach_reply() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let script = json!([turn("tab_b_approved"), {"text": "done"}]);
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": script.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let rpc = RpcRuntime::from_host(&host).await;
            let sid = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();

            let spawn_tab = |rpc: &Rc<RpcRuntime>| {
                let (c, s) = tokio::io::duplex(1 << 20);
                let (sr, sw) = tokio::io::split(s);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner { remote_admin: true },
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(c);
                (task, BufReader::new(cr), cw)
            };

            let (task_b, mut cr_b, mut cw_b) = spawn_tab(&rpc);
            rpc_send(
                &mut cw_b,
                json!({"jsonrpc":"2.0","id":10,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true,"approvals":true}}}),
            )
            .await;
            let init_b = next(&mut cr_b, "tab B init").await;
            assert!(init_b["error"].is_null(), "{init_b}");

            let (task_a, mut cr_a, mut cw_a) = spawn_tab(&rpc);
            rpc_send(
                &mut cw_a,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true,"approvals":true}}}),
            )
            .await;
            assert!(next(&mut cr_a, "tab A init").await["error"].is_null());
            rpc_send(
                &mut cw_a,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(next(&mut cr_a, "tab A ui.attach").await["error"].is_null());
            let conn_a = host.answerer.holder().expect("tab A holds answerer");

            rpc_send(
                &mut cw_a,
                json!({"jsonrpc":"2.0","id":3,"method":"agent.prompt","params":{"session_id":sid,"input":"write via tab a"}}),
            )
            .await;
            let ask_a = loop {
                let m = next(&mut cr_a, "tab A approval.request").await;
                if m["method"] == "approval.request" {
                    break m;
                }
            };

            // While approval is pending on Tab A, Tab B reclaims responder via `ui.attach(responder=true)`:
            // Tab B's `ui.attach` reply MUST arrive before the re-offered `approval.request`.
            rpc_send(
                &mut cw_b,
                json!({"jsonrpc":"2.0","id":11,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            let mut saw_attach_b = false;
            let ask_b = loop {
                let m = next(&mut cr_b, "tab B ui.attach and re-offered approval.request").await;
                if m["id"] == 11 {
                    assert!(m["error"].is_null(), "{m}");
                    assert_eq!(m["result"]["responder"], true, "{m}");
                    saw_attach_b = true;
                } else if m["method"] == "approval.request" {
                    assert!(saw_attach_b, "ui.attach reply must precede re-offered approval.request on tab B: {m}");
                    break m;
                }
            };

            // Tab A must have received $/cancel_request and no longer be UI responder.
            let mut cancelled_on_a = false;
            while !cancelled_on_a {
                let m = next(&mut cr_a, "tab A $/cancel_request").await;
                cancelled_on_a |= m["method"] == "$/cancel_request" && m["params"]["id"] == ask_a["id"];
            }
            assert!(cancelled_on_a);
            assert!(!host.shell.is_responder(conn_a), "replaced tab A must clear shell responder");
            assert!(!dir.path().join("tab_b_approved").exists());

            // Also test stray late reply from deposed Tab A doesn't break anything; Tab B approves cleanly.
            rpc_send(&mut cw_a, json!({"jsonrpc":"2.0","id":ask_a["id"],"result":{"decision":"deny"}})).await;
            rpc_send(&mut cw_b, json!({"jsonrpc":"2.0","id":ask_b["id"],"result":{"decision":"allow"}})).await;
            loop {
                let m = next(&mut cr_b, "turn completion after tab B allow").await;
                if is_turn_end(&m) {
                    break;
                }
            }
            assert!(dir.path().join("tab_b_approved").exists(), "tab B approval must execute the tool");

            drop((cw_a, cr_a, cw_b, cr_b));
            task_a.abort();
            task_b.abort();
            let _ = task_a.await;
            let _ = task_b.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn second_client_initialize_and_session_load_preserves_first_client_responder_and_pending_approval() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home_guard = super::rpc_harness::EnvGuard::set("MARE_HOME", home.path());
            let dir_a = tempfile::tempdir().unwrap();
            let dir_b = tempfile::tempdir().unwrap();
            let script_a = json!([
                turn("sess_a_approved"),
                { "text": "done a" }
            ]);
            let script_b = json!([
                { "text": "seeded b" },
                { "text": "done b" }
            ]);
            let base_opts = mare_host::HostOptions {
                cwd: dir_a.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": script_a.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt_a = manager.create_session(base_opts.clone()).await.unwrap();
            let s_a = rt_a.session_id.clone();

            // Seed a persisted session B and close it so Client B can load it via `session.load`.
            let opts_b = mare_host::HostOptions {
                cwd: dir_b.path().to_owned(),
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "preset": "read-only" },
                        "provider-faux": { "script_json": script_b.to_string() }
                    }
                }),
                ..base_opts.clone()
            };
            let rt_b_seed = manager.create_session(opts_b).await.unwrap();
            let s_b = rt_b_seed.session_id.clone();
            let rpc = RpcRuntime::new(manager.clone(), base_opts, rt_a.host.clone(), Some(s_a.clone()), false);

            let spawn_tab = |rpc: &Rc<RpcRuntime>| {
                let (c, s) = tokio::io::duplex(1 << 20);
                let (sr, sw) = tokio::io::split(s);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner { remote_admin: true },
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(c);
                (task, BufReader::new(cr), cw)
            };

            let (task_a, mut cr_a, mut cw_a) = spawn_tab(&rpc);
            rpc_send(
                &mut cw_a,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true,"approvals":true}}}),
            )
            .await;
            assert!(next(&mut cr_a, "client A init").await["error"].is_null());

            // Persist B and close it cleanly before triggering pending approval on A.
            rpc_send(
                &mut cw_a,
                json!({"jsonrpc":"2.0","id":2,"method":"agent.prompt","params":{"session_id":s_b,"input":"seed b"}}),
            )
            .await;
            let p_b = loop {
                let m = next(&mut cr_a, "seed b prompt").await;
                if m["id"] == 2 {
                    break m;
                }
            };
            let b_turn = p_b["result"]["turn_id"].as_str().unwrap().to_string();
            rpc_send(
                &mut cw_a,
                json!({"jsonrpc":"2.0","id":3,"method":"agent.wait","params":{"session_id":s_b,"turn_id":b_turn}}),
            )
            .await;
            while next(&mut cr_a, "seed b wait").await["id"] != 3 {}
            rpc_send(&mut cw_a, json!({"jsonrpc":"2.0","id":4,"method":"session.close","params":{"session_id":s_b}}))
                .await;
            while next(&mut cr_a, "close seeded b").await["id"] != 4 {}

            // Client A attaches UI as responder to Session A and leaves an approval pending on A.
            rpc_send(
                &mut cw_a,
                json!({"jsonrpc":"2.0","id":5,"method":"ui.attach","params":{"session_id":s_a,"responder":true}}),
            )
            .await;
            let att_a = loop {
                let m = next(&mut cr_a, "client A ui.attach").await;
                if m["id"] == 5 {
                    break m;
                }
            };
            assert_eq!(att_a["result"]["responder"], true, "{att_a}");
            let conn_a = rt_a.host.answerer.holder().expect("client A holds Session A answerer");
            assert!(rt_a.host.shell.is_responder(conn_a));

            rpc_send(
                &mut cw_a,
                json!({"jsonrpc":"2.0","id":6,"method":"agent.prompt","params":{"session_id":s_a,"input":"run touch"}}),
            )
            .await;
            let ask_a = loop {
                let m = next(&mut cr_a, "client A pending approval.request").await;
                if m["method"] == "approval.request" {
                    assert_eq!(m["params"]["session_id"], s_a, "{m}");
                    break m;
                }
            };

            // Client B connects (`initialize`) and loads Session B (`session.load`):
            // MUST NOT displace Client A's responder, AnswererSlot, or pending approval on Session A!
            let (task_b, mut cr_b, mut cw_b) = spawn_tab(&rpc);
            rpc_send(
                &mut cw_b,
                json!({"jsonrpc":"2.0","id":10,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"callbacks":true,"ui":true,"approvals":true,"elicitation":true}}}),
            )
            .await;
            let init_b = loop {
                let m = next(&mut cr_b, "client B init").await;
                if m["id"] == 10 {
                    break m;
                }
            };
            assert!(init_b["error"].is_null(), "{init_b}");
            assert_eq!(
                rt_a.host.answerer.holder(),
                Some(conn_a),
                "Client B initialize must not displace Client A AnswererSlot on Session A"
            );
            assert!(
                rt_a.host.shell.is_responder(conn_a),
                "Client B initialize must not displace Client A UI responder on Session A"
            );

            rpc_send(
                &mut cw_b,
                json!({"jsonrpc":"2.0","id":11,"method":"session.load","params":{"session_id":s_b}}),
            )
            .await;
            let loaded_b = loop {
                let m = next(&mut cr_b, "client B session.load B").await;
                if m["id"] == 11 {
                    break m;
                }
            };
            assert!(loaded_b["error"].is_null(), "{loaded_b}");
            let rt_b = rpc.manager.session(&s_b).expect("Session B loaded");
            let conn_b = rt_b.host.answerer.holder().expect("Client B holds Session B answerer");
            assert_ne!(conn_a, conn_b);
            assert_eq!(
                rt_a.host.answerer.holder(),
                Some(conn_a),
                "loading Session B must keep Client A as Session A answerer"
            );
            assert!(
                rt_a.host.shell.is_responder(conn_a),
                "loading Session B must keep Client A as Session A responder"
            );

            // Client A approves its still-pending approval on Session A without any $/cancel_request.
            rpc_send(&mut cw_a, json!({"jsonrpc":"2.0","id":ask_a["id"],"result":{"decision":"allow"}})).await;
            loop {
                let m = next(&mut cr_a, "Session A turn end after Client A approval").await;
                assert_ne!(
                    m["method"], "$/cancel_request",
                    "Session A approval must NOT have been cancelled by Client B initialize/load: {m}"
                );
                if m["method"] == "event"
                    && m["params"]["type"] == "turn/completed"
                    && m["params"]["session_id"] == s_a
                {
                    break;
                }
            }
            assert!(dir_a.path().join("sess_a_approved").exists(), "approved write on Session A must execute");

            drop((cw_a, cr_a, cw_b, cr_b));
            tokio::time::timeout(Duration::from_secs(5), task_a).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), task_b).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}
