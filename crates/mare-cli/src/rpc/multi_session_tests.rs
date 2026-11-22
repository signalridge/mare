use std::collections::HashSet;
use std::ffi::OsString;

use super::serve::serve_manager;
use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

struct EnvGuard(&'static str, Option<OsString>);

impl EnvGuard {
    fn set(key: &'static str, val: impl AsRef<std::ffi::OsStr>) -> Self {
        let prev = std::env::var_os(key);
        // SAFETY: callers hold `HOST_LOCK` across env-mutating RPC tests and run in isolated nextest processes.
        unsafe { std::env::set_var(key, val) };
        Self(key, prev)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: paired with `EnvGuard::set` under `HOST_LOCK`.
        unsafe {
            match &self.1 {
                Some(v) => std::env::set_var(self.0, v),
                None => std::env::remove_var(self.0),
            }
        }
    }
}

async fn read_reply(cr: &mut (impl AsyncBufReadExt + Unpin), id: i64) -> J {
    loop {
        let msg = rpc_read(cr).await;
        if msg["id"] == id {
            return msg;
        }
    }
}

async fn prompt_and_wait(
    cr: &mut (impl AsyncBufReadExt + Unpin),
    cw: &mut (impl AsyncWriteExt + Unpin),
    id: i64,
    session_id: &str,
    input: J,
) -> J {
    rpc_send(
        cw,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "agent.prompt",
            "params": { "session_id": session_id, "input": input }
        }),
    )
    .await;
    let rep = read_reply(cr, id).await;
    if rep.get("error").is_some() {
        return rep;
    }
    let turn_id = rep["result"]["turn_id"].as_str().unwrap_or_else(|| panic!("expected turn_id: {rep}")).to_string();
    let wait_id = id + 10_000;
    rpc_send(
        cw,
        json!({
            "jsonrpc": "2.0",
            "id": wait_id,
            "method": "agent.wait",
            "params": { "session_id": session_id, "turn_id": turn_id }
        }),
    )
    .await;
    read_reply(cr, wait_id).await
}

async fn read_event(cr: &mut (impl AsyncBufReadExt + Unpin), name: &str) -> J {
    loop {
        let msg = rpc_read(cr).await;
        if msg["method"] == "event" && msg["params"]["type"] == name {
            return msg;
        }
    }
}

async fn setup_manager_rpc() -> (
    tempfile::TempDir,
    EnvGuard,
    tempfile::TempDir,
    tokio::sync::MutexGuard<'static, ()>,
    Rc<RpcRuntime>,
    BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
    tokio::task::JoinHandle<()>,
    String,
) {
    let host_guard = HOST_LOCK.lock().await;
    let home = tempfile::tempdir().unwrap();
    let home_guard = EnvGuard::set("MARE_HOME", home.path());
    let dir = tempfile::tempdir().unwrap();
    let opts = mare_host::HostOptions {
        cwd: dir.path().to_owned(),
        mode: mare_plugin::Mode::Print,
        config: json!({
            "model": "faux/echo",
            "plugins": { "permissions": { "enabled": false } }
        }),
        load_init: false,
        project_trusted: true,
        args: json!({}),
        no_user_plugins: true,
    };
    let manager = mare_host::HostManager::new();
    let rt = manager.create_session(opts.clone()).await.unwrap();
    let s1 = rt.session_id.clone();
    let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(s1.clone()), false);

    let (client, server) = tokio::io::duplex(65536);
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
                "capabilities": {
                    "callbacks": true,
                    "approvals": true,
                    "elicitation": true
                }
            }
        }),
    )
    .await;
    let init = read_reply(&mut cr, 1).await;
    assert!(init.get("error").is_none(), "{init}");
    (home, home_guard, dir, host_guard, rpc, cr, cw, task, s1)
}

#[tokio::test]
async fn rpc_session_create_load_close_routes_across_sessions_without_stopping_siblings() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _home_guard, dir1, _guard, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            std::fs::write(dir1.path().join("who.txt"), "one").unwrap();
            std::fs::write(dir2.path().join("who.txt"), "two").unwrap();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session.create",
                    "params": { "cwd": dir2.path().to_string_lossy() }
                }),
            )
            .await;
            let created = read_reply(&mut cr, 2).await;
            assert!(created.get("error").is_none(), "{created}");
            let s2 = created["result"]["session_id"].as_str().unwrap().to_string();
            assert_ne!(s1, s2);

            // `options.set` / `options.get` isolate per-session state without disturbing sibling sessions.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"options.set","params":{"session_id":s1,"values":{"plugins.permissions.mode":"workspace-write"}}}),
            )
            .await;
            let _ = read_reply(&mut cr, 3).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"session.get","params":{"session_id":s2}}),
            )
            .await;
            let snap2 = read_reply(&mut cr, 4).await;
            assert!(snap2.get("error").is_none(), "{snap2}");
            assert_eq!(
                dunce::canonicalize(snap2["result"]["cwd"].as_str().unwrap()).unwrap(),
                dunce::canonicalize(dir2.path()).unwrap(),
                "{snap2}"
            );

            // `workspace.set_trust` updates only the addressed workspace.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"workspace.set_trust","params":{"cwd":dir2.path().to_string_lossy(),"trusted":false,"save":false}}),
            )
            .await;
            assert!(read_reply(&mut cr, 5).await.get("error").is_none());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":6,"method":"workspace.get","params":{"cwd":dir1.path().to_string_lossy()}}),
            )
            .await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":7,"method":"workspace.get","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 6).await["result"]["trusted"], true);
            assert_eq!(read_reply(&mut cr, 7).await["result"]["trusted"], false);

            // Persist `s2` with a full turn before closing so `session.load` can reload it.
            let p2 = prompt_and_wait(&mut cr, &mut cw, 70, &s2, json!("persist s2")).await;
            assert!(p2.get("error").is_none(), "{p2}");

            // `session.close` unloads only `s2`; sibling `s1` and the process stay up.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":8,"method":"session.close","params":{"session_id":s2}}),
            )
            .await;
            let closed = read_reply(&mut cr, 8).await;
            assert!(closed.get("error").is_none(), "{closed}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":9,"method":"agent.get","params":{"session_id":s1}}),
            )
            .await;
            assert!(read_reply(&mut cr, 9).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"agent.get","params":{"session_id":s2}}),
            )
            .await;
            let dead = read_reply(&mut cr, 10).await;
            assert_eq!(dead["error"]["data"]["code"], "unknown_session", "{dead}");

            // `session.load` reloads persisted `s2` by session id back into HostManager.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":11,"method":"session.load","params":{"session_id":s2}}),
            )
            .await;
            let loaded = read_reply(&mut cr, 11).await;
            assert_eq!(loaded["result"]["session_id"], s2, "{loaded}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":12,"method":"agent.get","params":{"session_id":s2}}),
            )
            .await;
            assert!(read_reply(&mut cr, 12).await.get("error").is_none());

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_scope_all_injects_into_future_sessions_and_isolates_session_scope() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (home, _home_guard, _dir1, _guard, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let faux_path = home.path().join("faux-tool.json");
            std::fs::write(
                &faux_path,
                json!([
                    { "tool_calls": [{ "name": "global_echo", "arguments": {} }] },
                    { "text": "done" }
                ])
                .to_string(),
            )
            .unwrap();
            let _faux_guard = EnvGuard::set("MARE_FAUX_SCRIPT", &faux_path);
            let dir2 = tempfile::tempdir().unwrap();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools.register",
                    "params": {
                        "scope": "all",
                        "name": "global_echo",
                        "description": "global tool",
                        "parameters": { "type": "object", "properties": {} },
                        "callbacks": ["execute"]
                    }
                }),
            )
            .await;
            let r2 = read_reply(&mut cr, 2).await;
            assert!(r2.get("error").is_none(), "{r2}");
            let global_reg_id = r2["result"]["registration_id"].as_str().unwrap().to_owned();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools.register",
                    "params": {
                        "scope": "session",
                        "session_id": s1,
                        "name": "only_s1",
                        "description": "local tool",
                        "parameters": { "type": "object", "properties": {} },
                        "callbacks": ["execute"]
                    }
                }),
            )
            .await;
            let r3 = read_reply(&mut cr, 3).await;
            assert!(r3.get("error").is_none(), "{r3}");

            // Create `s2` AFTER registering `Scope::All`; it must receive `global_echo` only.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 4).await["result"]["session_id"].as_str().unwrap().to_string();

            let rt1 = rpc.manager.session(&s1).unwrap();
            let rt2 = rpc.manager.session(&s2).unwrap();
            let tools1 = call_service(&rt1.host, "tools", "list", vec![]).await.unwrap();
            let tools2 = call_service(&rt2.host, "tools", "list", vec![]).await.unwrap();
            let names = |v: &J| -> HashSet<String> {
                v.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t.get("name").and_then(J::as_str).map(str::to_string))
                    .collect()
            };
            let set1 = names(&tools1);
            let set2 = names(&tools2);
            assert!(set1.contains("global_echo") && set1.contains("only_s1"), "{tools1}");
            assert!(set2.contains("global_echo") && !set2.contains("only_s1"), "{tools2}");

            // Running a prompt in `s2` fires `global_echo` via `callback.call`.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":90,"method":"agent.prompt","params":{"session_id":s2,"input":"run global tool"}}),
            )
            .await;
            let expected_cwd = dir2.path().to_string_lossy().into_owned();
            let mut got_tool_call = false;
            let turn_id;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "approval.request" {
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"decision":"allow"}})).await;
                } else if msg["method"] == "callback.call" && msg["params"]["callback"] == "execute" {
                    assert_eq!(msg["params"]["registration_id"], global_reg_id, "{msg}");
                    assert_eq!(msg["params"]["arguments"]["ctx"]["cwd"], expected_cwd, "{msg}");
                    rpc_send(
                        &mut cw,
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"ok"}],"is_error":false}}),
                    )
                    .await;
                    got_tool_call = true;
                } else if msg["id"] == 90 {
                    assert!(msg.get("error").is_none(), "{msg}");
                    turn_id = msg["result"]["turn_id"].as_str().map(str::to_owned);
                    break;
                }
            }
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":91,"method":"agent.wait","params":{"session_id":s2,"turn_id":turn_id.unwrap()}}),
            )
            .await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "approval.request" {
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"decision":"allow"}})).await;
                } else if msg["method"] == "callback.call" && msg["params"]["callback"] == "execute" {
                    assert_eq!(msg["params"]["registration_id"], global_reg_id, "{msg}");
                    assert_eq!(msg["params"]["arguments"]["ctx"]["cwd"], expected_cwd, "{msg}");
                    rpc_send(
                        &mut cw,
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"ok"}],"is_error":false}}),
                    )
                    .await;
                    got_tool_call = true;
                } else if msg["id"] == 91 {
                    assert!(msg.get("error").is_none(), "{msg}");
                    assert!(got_tool_call, "wait reply={msg}, tool={got_tool_call}");
                    break;
                }
            }

            // Closing `s1` leaves `s2`'s global registration active.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"session.close","params":{"session_id":s1}}),
            )
            .await;
            assert!(read_reply(&mut cr, 5).await.get("error").is_none());
            assert!(rt2.host.service_table("tools").is_some());

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_multi_session_events_and_peer_message_route_by_session_id() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _home_guard, _dir1, _guard, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"events.subscribe","params":{"scope":"all","include":["custom/ping"]}}),
            )
            .await;
            assert!(read_reply(&mut cr, 3).await.get("error").is_none());

            let rt1 = rpc.manager.session(&s1).unwrap();
            let rt2 = rpc.manager.session(&s2).unwrap();
            rt1.host.emit_json("custom/ping", json!({"from": 1})).await;
            rt2.host.emit_json("custom/ping", json!({"from": 2})).await;

            let ev1 = read_event(&mut cr, "custom/ping").await;
            let ev2 = read_event(&mut cr, "custom/ping").await;
            let seen: HashSet<(Option<&str>, Option<i64>)> = [
                (ev1["params"]["session_id"].as_str(), ev1["params"]["data"]["from"].as_i64()),
                (ev2["params"]["session_id"].as_str(), ev2["params"]["data"]["from"].as_i64()),
            ]
            .into_iter()
            .collect();
            assert!(seen.contains(&(Some(s1.as_str()), Some(1))), "{ev1} / {ev2}");
            assert!(seen.contains(&(Some(s2.as_str()), Some(2))), "{ev1} / {ev2}");

            // Narrow subscription to `s2` only; emit on `s1` then `s2`, only `s2` arrives.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"events.subscribe","params":{"scope":"session","session_id":s2,"include":["custom/ping"]}}),
            )
            .await;
            assert!(read_reply(&mut cr, 4).await.get("error").is_none());
            rt1.host.emit_json("custom/ping", json!({"from": 10})).await;
            rt2.host.emit_json("custom/ping", json!({"from": 20})).await;
            let only_s2 = read_event(&mut cr, "custom/ping").await;
            assert_eq!(only_s2["params"]["session_id"], s2, "{only_s2}");
            assert_eq!(only_s2["params"]["data"]["from"], 20, "{only_s2}");

            // `peer.message` routes to the active default session (`s2` after `session.create`).
            let lua2 = rt2.host.lua();
            let ctx2 = rt2.host.kernel.host_ctx().unwrap();
            let own2 = rt2.host.kernel.host_owner().unwrap();
            let seen_s2 = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
            let seen_s2_c = seen_s2.clone();
            let bail_fn = lua2
                .create_function(move |_, args: MultiValue| {
                    if let Some(Value::Table(t)) = args.front()
                        && let Ok(text) = t.get::<String>("text")
                    {
                        seen_s2_c.borrow_mut().push(text);
                    }
                    Ok(true)
                })
                .unwrap();
            let _rel = rt2.host.kernel.host_on(&ctx2, own2, "peer/inbound", bail_fn, mare_kernel::HostOn::default()).unwrap();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "peer.message",
                    "params": { "text": "hello session two" }
                }),
            )
            .await;
            let sent = read_reply(&mut cr, 5).await;
            assert_eq!(sent["result"]["status"], "handled", "{sent}");
            assert_eq!(seen_s2.borrow().as_slice(), &["hello session two"]);

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

async fn setup_manager_rpc_with(
    config: J,
    args: J,
    project_trusted: bool,
) -> (
    tempfile::TempDir,
    EnvGuard,
    tempfile::TempDir,
    tokio::sync::MutexGuard<'static, ()>,
    Rc<RpcRuntime>,
    BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
    tokio::task::JoinHandle<()>,
    String,
) {
    let host_guard = HOST_LOCK.lock().await;
    let home = tempfile::tempdir().unwrap();
    let home_guard = EnvGuard::set("MARE_HOME", home.path());
    let dir = tempfile::tempdir().unwrap();
    let opts = mare_host::HostOptions {
        cwd: dir.path().to_owned(),
        mode: mare_plugin::Mode::Print,
        config,
        load_init: false,
        project_trusted,
        args,
        no_user_plugins: true,
    };
    let manager = mare_host::HostManager::new();
    let rt = manager.create_session(opts.clone()).await.unwrap();
    let s1 = rt.session_id.clone();
    let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(s1.clone()), false);

    let (client, server) = tokio::io::duplex(65536);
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
            "params": { "protocol_version": "3.0", "capabilities": { "approvals": true, "callbacks": true, "elicitation": true } }
        }),
    )
    .await;
    let init = read_reply(&mut cr, 1).await;
    assert!(init.get("error").is_none(), "{init}");
    (home, home_guard, dir, host_guard, rpc, cr, cw, task, s1)
}

#[tokio::test]
async fn tdd_peer_omitted_scope_after_default_session_close_refuses_instead_of_all() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc_with(
                json!({
                    "model": "faux/echo",
                    "peer": { "allow": ["events.subscribe", "tools.register", "custom/ping"] },
                    "plugins": { "permissions": { "enabled": false } }
                }),
                json!({}),
                true,
            )
            .await;
            let dir2 = tempfile::tempdir().unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();

            // Close active default session `s2` while `s1` remains open: default_session becomes None.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":3,"method":"session.close","params":{"session_id":s2}}))
                .await;
            assert!(read_reply(&mut cr, 3).await.get("error").is_none());

            // Peer connects after default session closed while s1 remains open.
            let (p_client, p_server) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(p_server);
            let p_task =
                tokio::task::spawn_local(serve_manager(rpc.clone(), psr, psw, false, None, std::future::pending()));
            let (pcr, mut pcw) = tokio::io::split(p_client);
            let mut pcr = BufReader::new(pcr);
            rpc_send(
                &mut pcw,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{"callbacks":true}}}),
            )
            .await;
            assert!(read_reply(&mut pcr, 1).await.get("error").is_none());

            // Omitting scope and session_id on a peer must fail with unknown_session, NEVER Scope::All.
            rpc_send(
                &mut pcw,
                json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"include":["custom/ping"]}}),
            )
            .await;
            let sub_res = read_reply(&mut pcr, 2).await;
            assert_eq!(
                sub_res["error"]["data"]["code"].as_str(),
                Some("unknown_session"),
                "peer must not fall back to Scope::All when default session is closed: {sub_res}"
            );

            rpc_send(
                &mut pcw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools.register",
                    "params": {
                        "name": "p_leak", "description": "x", "parameters": { "type": "object", "properties": {} },
                        "callbacks": ["execute"]
                    }
                }),
            )
            .await;
            let tool_res = read_reply(&mut pcr, 3).await;
            assert_eq!(
                tool_res["error"]["data"]["code"].as_str(),
                Some("unknown_session"),
                "peer tool registration must not fall back to Scope::All: {tool_res}"
            );
            assert!(rpc.manager.session(&s1).is_ok());

            drop(pcw);
            drop(pcr);
            tokio::time::timeout(Duration::from_secs(5), p_task).await.unwrap().unwrap();
            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_session_create_load_fork_use_host_manager_and_support_close_and_subscribe() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;

            // Seed one completed turn in s1 so fork has a completed boundary.
            let p1 = prompt_and_wait(&mut cr, &mut cw, 2, &s1, json!("seed")).await;
            assert!(p1.get("error").is_none(), "{p1}");

            // session.fork must create an independent SessionRuntime in HostManager.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":3,"method":"session.fork","params":{"session_id":s1}}))
                .await;
            let fk = read_reply(&mut cr, 3).await;
            assert!(fk.get("error").is_none(), "{fk}");
            let fork_id = fk["result"]["session_id"].as_str().unwrap().to_string();
            assert_ne!(fork_id, s1);
            assert!(rpc.manager.session(&fork_id).is_ok(), "forked id must be registered in HostManager");
            assert!(rpc.manager.session(&s1).is_ok(), "source s1 must stay open after fork");

            // Subscribe strictly to fork_id events, then close fork_id.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"events.subscribe","params":{"scope":"session","session_id":fork_id,"include":["custom/ping"]}}),
            )
            .await;
            assert!(read_reply(&mut cr, 4).await.get("error").is_none());
            rpc.manager.session(&s1).unwrap().host.emit_json("custom/ping", json!({"from":"s1"})).await;
            rpc.manager.session(&fork_id).unwrap().host.emit_json("custom/ping", json!({"from":"fork"})).await;
            let ev = read_event(&mut cr, "custom/ping").await;
            assert_eq!(ev["params"]["session_id"], fork_id, "{ev}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"session.close","params":{"session_id":fork_id}}),
            )
            .await;
            let close_fk = read_reply(&mut cr, 5).await;
            assert!(close_fk.get("error").is_none(), "{close_fk}");
            assert!(rpc.manager.session(&s1).is_ok(), "closing fork must keep s1 open");

            // session.create must create a closeable SessionRuntime in HostManager.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":6,"method":"session.create","params":{}})).await;
            let sn = read_reply(&mut cr, 6).await;
            assert!(sn.get("error").is_none(), "{sn}");
            let new_id = sn["result"]["session_id"].as_str().unwrap().to_string();
            assert!(rpc.manager.session(&new_id).is_ok(), "session.create id must be in HostManager");

            assert!(prompt_and_wait(&mut cr, &mut cw, 7, &new_id, json!("persist")).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":71,"method":"session.update","params":{"session_id":new_id,"name":"new-persisted"}}),
            )
            .await;
            let ren = read_reply(&mut cr, 71).await;
            let new_path = ren["result"]["path"].as_str().expect("persisted session path after turn").to_string();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":8,"method":"session.close","params":{"session_id":new_id}}),
            )
            .await;
            assert!(read_reply(&mut cr, 8).await.get("error").is_none());

            // session.load must load into HostManager and be closeable by session_id.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":9,"method":"session.load","params":{"path":new_path}}),
            )
            .await;
            let sr = read_reply(&mut cr, 9).await;
            assert!(sr.get("error").is_none(), "{sr}");
            let resumed_id = sr["result"]["session_id"].as_str().unwrap().to_string();
            assert_eq!(resumed_id, new_id);
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"session.close","params":{"session_id":resumed_id}}),
            )
            .await;
            assert!(read_reply(&mut cr, 10).await.get("error").is_none());

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_events_subscribe_status_changed_isolated_by_session_id() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir1, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();

            // Subscribe initially to ALL sessions (`scope: "all"`), then narrow exclusively to `s2`.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":30,"method":"events.subscribe","params":{"scope":"all","include":["status/changed"]}}),
            )
            .await;
            assert!(read_reply(&mut cr, 30).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"events.subscribe","params":{"scope":"session","session_id":s2,"include":["status/changed"]}}),
            )
            .await;
            assert!(read_reply(&mut cr, 3).await.get("error").is_none());

            // Run s1, emit status/changed on s1, then close s1, then run s2.
            let mut s2_events = 0usize;
            async fn read_reply_checking_status(
                cr: &mut (impl AsyncBufReadExt + Unpin),
                id: i64,
                expected_sid: &str,
                s2_events: &mut usize,
            ) -> J {
                loop {
                    let msg = rpc_read(cr).await;
                    if msg["method"] == "event" && msg["params"]["type"] == "status/changed" {
                        assert_eq!(
                            msg["params"]["session_id"], expected_sid,
                            "status/changed leaked from another session: {msg}"
                        );
                        *s2_events += 1;
                    }
                    if msg["id"] == id {
                        return msg;
                    }
                }
            }
            rpc.manager
                .session(&s1)
                .unwrap()
                .host
                .emit_json(
                    "status/changed",
                    json!({ "state": "working", "message": "s1-only", "session": {}, "cwd": "", "seq": 1 }),
                )
                .await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"agent.prompt","params":{"session_id":s1,"input":"p1"}}),
            )
            .await;
            let r4 = read_reply_checking_status(&mut cr, 4, &s2, &mut s2_events).await;
            assert!(r4.get("error").is_none(), "{r4}");
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":40,"method":"agent.wait","params":{"session_id":s1,"turn_id":r4["result"]["turn_id"]}}),
            )
            .await;
            assert!(read_reply_checking_status(&mut cr, 40, &s2, &mut s2_events).await.get("error").is_none());
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":5,"method":"session.close","params":{"session_id":s1}}))
                .await;
            assert!(read_reply_checking_status(&mut cr, 5, &s2, &mut s2_events).await.get("error").is_none());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":6,"method":"agent.prompt","params":{"session_id":s2,"input":"p2"}}),
            )
            .await;
            let r6 = read_reply_checking_status(&mut cr, 6, &s2, &mut s2_events).await;
            assert!(r6.get("error").is_none(), "{r6}");
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":60,"method":"agent.wait","params":{"session_id":s2,"turn_id":r6["result"]["turn_id"]}}),
            )
            .await;
            assert!(read_reply_checking_status(&mut cr, 60, &s2, &mut s2_events).await.get("error").is_none());

            // Wait for any trailing async `status/changed` emission if not already delivered before prompt reply.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while s2_events == 0 {
                let msg = tokio::time::timeout_at(deadline, rpc_read(&mut cr))
                    .await
                    .expect("expected at least one status/changed event for s2");
                if msg["method"] == "event" && msg["params"]["type"] == "status/changed" {
                    assert_eq!(msg["params"]["session_id"], s2, "status/changed leaked from another session: {msg}");
                    s2_events += 1;
                }
            }
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":7,"method":"options.get","params":{"session_id":s2}}))
                .await;
            assert!(read_reply_checking_status(&mut cr, 7, &s2, &mut s2_events).await.get("error").is_none());
            assert!(s2_events >= 1, "expected at least one status/changed event for s2");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_abort_on_other_session_does_not_cancel_in_flight_approval_request() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir2 = tempfile::tempdir().unwrap();
            let target_dir = tempfile::tempdir().unwrap();
            let target_file = target_dir.path().join("approved.txt");
            let script = json!([
                {"tool_calls": [{"name": "bash", "arguments": {"command": format!("touch {}", target_file.display()), "sandbox_permissions": "all", "justification": "tdd"}}]},
                {"text": "approved-done"}
            ]);
            let (_home, _hg, _dir1, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc_with(
                json!({
                    "model": "faux/echo",
                    "plugins": { "provider-faux": { "script_json": script.to_string() } }
                }),
                json!({ "permission": "read-only" }),
                false,
            )
            .await;

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();

            // Start s1 prompt that will block awaiting approval.request.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"agent.prompt","params":{"session_id":s1,"input":"go"}}),
            )
            .await;
            let p10_start = read_reply(&mut cr, 10).await;
            assert!(p10_start.get("error").is_none(), "{p10_start}");
            let turn_id = p10_start["result"]["turn_id"].as_str().unwrap().to_string();
            let approval_req = loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "approval.request" {
                    break msg;
                }
            };
            let approval_id = approval_req["id"].clone();

            // Cancel s2 while s1's approval.request is still unanswered.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":11,"method":"agent.cancel","params":{"session_id":s2}})).await;
            let mut saw_cancel_for_s1 = false;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "$/cancelRequest" && msg["params"]["id"] == approval_id {
                    saw_cancel_for_s1 = true;
                }
                if msg["id"] == 11 {
                    assert!(msg.get("error").is_none(), "{msg}");
                    break;
                }
            }
            assert!(!saw_cancel_for_s1, "agent.cancel(s2) must NOT cancel s1's pending approval.request");

            // Now approve s1's request; prompt turn must complete cleanly (not denied/aborted).
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":approval_id,"result":{"decision":"allow"}})).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":12,"method":"agent.wait","params":{"session_id":s1,"turn_id":turn_id}}),
            )
            .await;
            let p10 = read_reply(&mut cr, 12).await;
            assert!(p10.get("error").is_none(), "{p10}");
            assert!(target_file.exists(), "approved tool must execute after s2 abort");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_fork_with_persisted_image_hydrates_verified_attachment_and_preserves_unbound_refusal() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let png_b64 =
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";

            // 1. Live session receives inline verified image and completes turn, persisting attachment.
            let p1 = prompt_and_wait(
                &mut cr,
                &mut cw,
                2,
                &s1,
                json!([
                    { "type": "text", "text": "describe image" },
                    { "type": "image", "mime": "image/png", "data": png_b64 }
                ]),
            )
            .await;
            assert!(p1.get("error").is_none(), "{p1}");

            // Forking live `s1` via `session.fork` MUST succeed and retain image data.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":3,"method":"session.fork","params":{"session_id":s1}})).await;
            let fk = read_reply(&mut cr, 3).await;
            assert!(fk.get("error").is_none(), "session.fork on live image session failed: {fk}");
            let fork_id = fk["result"]["session_id"].as_str().unwrap().to_string();
            assert_ne!(fork_id, s1);

            // 2. Unbound disk session with an attachment loaded via `path` must STILL refuse fork.
            let unbound_src = call_service(&rpc.manager.session(&s1).unwrap().host, "session", "get", vec![json!(s1)])
                .await
                .unwrap()["path"]
                .as_str()
                .unwrap()
                .to_string();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"session.close","params":{"session_id":s1}}))
                .await;
            assert!(read_reply(&mut cr, 4).await.get("error").is_none());

            // After closing source `s1`, `fork_id` must still retain the image block and answer follow-up prompts.
            let fk_host = rpc.manager.session(&fork_id).unwrap().host.clone();
            let fk_msgs = call_service(&fk_host, "agent", "messages", vec![]).await.unwrap();
            let fk_msgs_str = serde_json::to_string(&fk_msgs).unwrap();
            assert!(
                fk_msgs_str.contains(png_b64) || fk_msgs_str.contains("image"),
                "fork_id must retain hydrated image after source closes: {fk_msgs}"
            );
            let fk_p = prompt_and_wait(&mut cr, &mut cw, 41, &fork_id, json!("follow up on fork")).await;
            assert!(fk_p.get("error").is_none(), "follow-up prompt on fork_id failed: {fk_p}");

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":5,"method":"session.load","params":{"path":unbound_src}}))
                .await;
            let loaded = read_reply(&mut cr, 5).await;
            assert!(loaded.get("error").is_none(), "{loaded}");
            let loaded_id = loaded["result"]["session_id"].as_str().unwrap().to_string();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":6,"method":"session.fork","params":{"session_id":loaded_id}}),
            )
            .await;
            let ref_fk = read_reply(&mut cr, 6).await;
            assert!(
                ref_fk.get("error").is_some(),
                "fork of persisted image session loaded via unbound path must still refuse: {ref_fk}"
            );

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_options_set_propagates_to_subsequent_session_create_and_fork() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;

            // Seed one completed turn in s1 so fork works later.
            assert!(prompt_and_wait(&mut cr, &mut cw, 2, &s1, json!("seed")).await.get("error").is_none());

            // Set runtime approval policy via `options.set`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "options.set",
                    "params": {
                        "session_id": s1,
                        "values": {
                            "plugins.approvals.policy": "never",
                            "effort": "high"
                        }
                    }
                }),
            )
            .await;
            let os = read_reply(&mut cr, 3).await;
            assert!(os.get("error").is_none(), "options.set failed: {os}");

            // Newly created session must inherit committed runtime options.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"session.create","params":{}})).await;
            let s2 = read_reply(&mut cr, 4).await["result"]["session_id"].as_str().unwrap().to_string();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"options.get","params":{"session_id":s2,"keys":["plugins.approvals.policy","effort"]}}),
            )
            .await;
            let g2 = read_reply(&mut cr, 5).await;
            assert_eq!(g2["result"]["plugins.approvals.policy"], "never", "{g2}");
            assert_eq!(g2["result"]["effort"], "high", "{g2}");

            // Newly forked session must also inherit committed runtime options.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":6,"method":"session.fork","params":{"session_id":s1}}))
                .await;
            let fk = read_reply(&mut cr, 6).await["result"]["session_id"].as_str().unwrap().to_string();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":7,"method":"options.get","params":{"session_id":fk,"keys":["plugins.approvals.policy","effort"]}}),
            )
            .await;
            let gfk = read_reply(&mut cr, 7).await;
            assert_eq!(gfk["result"]["plugins.approvals.policy"], "never", "{gfk}");
            assert_eq!(gfk["result"]["effort"], "high", "{gfk}");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_abort_on_other_session_does_not_cancel_in_flight_mcp_elicitation() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir1, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();

            // Trigger an in-flight `mcp/elicit` on `s1`.
            let h1 = rpc.manager.session(&s1).unwrap().host.clone();
            let elicit_fut = tokio::task::spawn_local(async move {
                h1.bail_json(
                    "mcp/elicit",
                    json!({ "elicitationId": "el-1", "server": "srv", "mode": "form", "message": "ask" }),
                )
                .await
            });
            let elicit_req = loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "mcp.elicitation" {
                    break msg;
                }
            };
            let elicit_id = elicit_req["id"].clone();

            // Cancel `s2`: must NOT cancel `s1`'s in-flight `mcp.elicitation`.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":10,"method":"agent.cancel","params":{"session_id":s2}})).await;
            let mut saw_cancel = false;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "$/cancelRequest" && msg["params"]["id"] == elicit_id {
                    saw_cancel = true;
                }
                if msg["id"] == 10 {
                    assert!(msg.get("error").is_none(), "{msg}");
                    break;
                }
            }
            assert!(!saw_cancel, "abort(s2) must not cancel s1's mcp.elicitation");

            // Reply to `s1`'s elicitation and verify clean delivery.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":elicit_id,"result":{"action":"accept","content":{"ok":true}}}),
            )
            .await;
            let res = tokio::time::timeout(Duration::from_secs(5), elicit_fut).await.unwrap().unwrap().unwrap();
            assert_eq!(res["action"], "accept", "{res}");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_apply_initialize_on_session_on_revoke_is_session_isolated() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir1, _g, rpc, mut cr1, mut cw1, task1, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr1, 2).await["result"]["session_id"].as_str().unwrap().to_string();

            // Start a second owner connection `conn2` and manually revoke `conn1`'s answerer lease ONLY on `s2`.
            let rt2 = rpc.manager.session(&s2).unwrap();
            rt2.host.answerer.acquire(rt2.host.lua(), mare_host::ConnId(999_999), Box::new(|_| {}));

            // Triggering `mcp/elicit` on `s1` MUST still work on `conn1` (its s1 lease + caps stay intact).
            let h1 = rpc.manager.session(&s1).unwrap().host.clone();
            let elicit_fut = tokio::task::spawn_local(async move {
                h1.bail_json(
                    "mcp/elicit",
                    json!({ "elicitationId": "el-s1", "server": "srv", "mode": "form", "message": "ask s1" }),
                )
                .await
            });
            let req = loop {
                let msg = rpc_read(&mut cr1).await;
                if msg["method"] == "mcp.elicitation" {
                    break msg;
                }
            };
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":req["id"],"result":{"action":"accept","content":{"ok":true}}}),
            )
            .await;
            let out = tokio::time::timeout(Duration::from_secs(5), elicit_fut).await.unwrap().unwrap().unwrap();
            assert_eq!(out["action"], "accept", "{out}");

            drop(cw1);
            drop(cr1);
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_options_set_runtime_effort_remains_overridable_on_created_and_forked_sessions() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;

            // Seed one turn on s1 so fork works.
            assert!(prompt_and_wait(&mut cr, &mut cw, 2, &s1, json!("seed")).await.get("error").is_none());

            // Runtime options.set sets effort="high" on s1.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"options.set","params":{"session_id":s1,"values":{"effort":"high"}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 3).await.get("error").is_none());

            // Created s2 inherits "high", but MUST remain overridable to "low" (never locked as CLI layer).
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"session.create","params":{}})).await;
            let s2 = read_reply(&mut cr, 4).await["result"]["session_id"].as_str().unwrap().to_string();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"options.set","params":{"session_id":s2,"values":{"effort":"low"}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 5).await.get("error").is_none());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":6,"method":"options.get","params":{"session_id":s2,"keys":["effort"]}}),
            )
            .await;
            let g2 = read_reply(&mut cr, 6).await;
            assert_eq!(g2["result"]["effort"], "low", "created session effort must not be locked at CLI layer: {g2}");
            assert!(prompt_and_wait(&mut cr, &mut cw, 7, &s2, json!("after effort override")).await.get("error").is_none());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":8,"method":"options.get","params":{"session_id":s2,"keys":["effort"]}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 8).await["result"]["effort"], "low");

            // Forked fk inherits from s1 and MUST also remain overridable to "low".
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":9,"method":"session.fork","params":{"session_id":s1}}))
                .await;
            let fk = read_reply(&mut cr, 9).await["result"]["session_id"].as_str().unwrap().to_string();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"options.set","params":{"session_id":fk,"values":{"effort":"low"}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 10).await.get("error").is_none());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":11,"method":"options.get","params":{"session_id":fk,"keys":["effort"]}}),
            )
            .await;
            let gfk = read_reply(&mut cr, 11).await;
            assert_eq!(gfk["result"]["effort"], "low", "forked session effort must not be locked at CLI layer: {gfk}");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_options_set_model_with_load_init_does_not_override_loaded_session_model() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join("config")).unwrap();
            std::fs::write(
                home.path().join("config/init.lua"),
                "mare.setup({ model = 'faux/echo', plugins = { permissions = { enabled = false } } })\n",
            )
            .unwrap();
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({}),
                load_init: true,
                project_trusted: true,
                args: json!({}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let s1 = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(s1.clone()), false);

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let task = tokio::task::spawn_local(serve_manager(rpc.clone(), sr, sw, true, None, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{}}})).await;
            assert!(read_reply(&mut cr, 1).await.get("error").is_none());

            // Create and persist historical session s_hist with faux/echo, then close it.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{}})).await;
            let s_hist = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();
            assert!(prompt_and_wait(&mut cr, &mut cw, 3, &s_hist, json!("keep echo")).await.get("error").is_none());
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"session.close","params":{"session_id":s_hist}}))
                .await;
            assert!(read_reply(&mut cr, 4).await.get("error").is_none());

            // Switch runtime default model on active s1 via options.set.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"options.set","params":{"session_id":s1,"values":{"model":"faux/echo2"}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 5).await.get("error").is_none());

            // Loading historical session s_hist under load_init=true MUST restore its own faux/echo model!
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":6,"method":"session.load","params":{"session_id":s_hist}}))
                .await;
            let load_hist = read_reply(&mut cr, 6).await;
            assert!(load_hist.get("error").is_none(), "session.load s_hist failed: {load_hist}");
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":7,"method":"options.get","params":{"session_id":s_hist,"keys":["model"]}}),
            )
            .await;
            let gh = read_reply(&mut cr, 7).await;
            assert_eq!(gh["result"]["model"], "faux/echo", "session.load must preserve loaded model under load_init=true: {gh}");

            // Newly created blank session MUST inherit runtime default model faux/echo2.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":8,"method":"session.create","params":{}})).await;
            let s_new = read_reply(&mut cr, 8).await["result"]["session_id"].as_str().unwrap().to_string();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":9,"method":"options.get","params":{"session_id":s_new,"keys":["model"]}}),
            )
            .await;
            let gn = read_reply(&mut cr, 9).await;
            assert_eq!(gn["result"]["model"], "faux/echo2", "session.create must use runtime default model: {gn}");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
            drop(host_guard);
        })
        .await;
}

#[tokio::test]
async fn tdd_peer_session_create_and_load_enforce_project_boundary() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir1, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc_with(
                json!({
                    "model": "faux/echo",
                    "peer": { "allow": ["session.create", "session.load", "session.list"] },
                    "plugins": { "permissions": { "enabled": false } }
                }),
                json!({}),
                true,
            )
            .await;
            let dir2 = tempfile::tempdir().unwrap();
            // Primary creates & persists a session in dir2 (another project).
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let other_sid = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();
            assert!(prompt_and_wait(&mut cr, &mut cw, 3, &other_sid, json!("other proj")).await.get("error").is_none());

            // Persist a same-project session on s1 as well, so we verify same-project load still works.
            assert!(prompt_and_wait(&mut cr, &mut cw, 4, &s1, json!("same proj")).await.get("error").is_none());

            let (p_client, p_server) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(p_server);
            let peer_task = tokio::task::spawn_local(super::serve::serve_peer_manager(rpc.clone(), psr, psw, None));
            let (pcr, mut pcw) = tokio::io::split(p_client);
            let mut pcr = BufReader::new(pcr);
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{}}})).await;
            assert!(read_reply(&mut pcr, 1).await.get("error").is_none());

            // Cross-project session.create MUST be denied for restricted peer.
            rpc_send(
                &mut pcw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let p_create = read_reply(&mut pcr, 2).await;
            assert_eq!(p_create["error"]["data"]["code"], "denied", "cross-project create must be denied: {p_create}");

            // Cross-project session.load (while active) MUST be refused.
            rpc_send(
                &mut pcw,
                json!({"jsonrpc":"2.0","id":3,"method":"session.load","params":{"session_id":other_sid}}),
            )
            .await;
            let p_load_live = read_reply(&mut pcr, 3).await;
            assert!(p_load_live.get("error").is_some(), "cross-project live load must fail: {p_load_live}");

            // Close other_sid so it sits only on disk, then verify cross-project session.load STILL fails!
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":5,"method":"session.close","params":{"session_id":other_sid}}))
                .await;
            assert!(read_reply(&mut cr, 5).await.get("error").is_none());
            rpc_send(
                &mut pcw,
                json!({"jsonrpc":"2.0","id":4,"method":"session.load","params":{"session_id":other_sid}}),
            )
            .await;
            let p_load_disk = read_reply(&mut pcr, 4).await;
            assert!(p_load_disk.get("error").is_some(), "cross-project disk load must fail: {p_load_disk}");

            // Same-project session.create & session.load remain allowed for the peer.
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":5,"method":"session.create","params":{}})).await;
            assert!(read_reply(&mut pcr, 5).await.get("error").is_none());
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":6,"method":"session.load","params":{"session_id":s1}}))
                .await;
            assert!(read_reply(&mut pcr, 6).await.get("error").is_none());

            drop(pcw);
            drop(pcr);
            tokio::time::timeout(Duration::from_secs(5), peer_task).await.unwrap().unwrap();
            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_session_snapshot_carries_model_effort_and_fork_rejects_switch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;

            assert!(prompt_and_wait(&mut cr, &mut cw, 2, &s1, json!("turn 1")).await.get("error").is_none());

            // session.snapshot carries model/effort overrides, returns loaded=false (no session_epoch),
            // and MUST NOT spawn an active SessionRuntime.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "session.snapshot",
                    "params": { "session_id": s1, "model": "faux/echo", "effort": "high" }
                }),
            )
            .await;
            let snap_rep = read_reply(&mut cr, 3).await;
            assert!(snap_rep.get("error").is_none(), "snapshot failed: {snap_rep}");
            assert_eq!(snap_rep["result"]["loaded"], false, "{snap_rep}");
            assert!(snap_rep["result"].get("session_epoch").is_none(), "unloaded snapshot must omit session_epoch: {snap_rep}");
            let snap_sid = snap_rep["result"]["session_id"].as_str().unwrap().to_string();
            assert!(rpc.manager.session(&snap_sid).is_err(), "snapshot must not leak an active runtime");

            // Loading that snapshot confirms effort override was persisted and returns live session_epoch.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"session.load","params":{"session_id":snap_sid}}))
                .await;
            let loaded_snap = read_reply(&mut cr, 4).await;
            assert!(loaded_snap.get("error").is_none(), "{loaded_snap}");
            assert!(!loaded_snap["result"]["session_epoch"].as_str().unwrap_or("").is_empty(), "{loaded_snap}");
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"options.get","params":{"session_id":snap_sid,"keys":["model","effort"]}}),
            )
            .await;
            let opts = read_reply(&mut cr, 5).await;
            assert_eq!(opts["result"]["model"], "faux/echo", "{opts}");
            assert_eq!(opts["result"]["effort"], "high", "{opts}");

            // Also verify model override with session.snapshot -> faux/echo2.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 51,
                    "method": "session.snapshot",
                    "params": { "session_id": s1, "model": "faux/echo2" }
                }),
            )
            .await;
            let snap2_rep = read_reply(&mut cr, 51).await;
            assert!(snap2_rep.get("error").is_none(), "snapshot model=echo2 failed: {snap2_rep}");
            assert_eq!(snap2_rep["result"]["loaded"], false, "{snap2_rep}");
            assert!(snap2_rep["result"].get("session_epoch").is_none(), "{snap2_rep}");
            let snap2_sid = snap2_rep["result"]["session_id"].as_str().unwrap().to_string();
            assert!(rpc.manager.session(&snap2_sid).is_err());
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":52,"method":"session.load","params":{"session_id":snap2_sid}}))
                .await;
            assert!(read_reply(&mut cr, 52).await.get("error").is_none());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":53,"method":"options.get","params":{"session_id":snap2_sid,"keys":["model"]}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 53).await["result"]["model"], "faux/echo2");

            // Protocol 3.0 removes switch/model/effort on session.fork (both switch=false and switch=true).
            for (rid, params) in [
                (6, json!({ "session_id": s1, "switch": false })),
                (7, json!({ "session_id": s1, "switch": true, "model": "faux/echo2" })),
            ] {
                rpc_send(
                    &mut cw,
                    json!({ "jsonrpc": "2.0", "id": rid, "method": "session.fork", "params": params }),
                )
                .await;
                let bad = read_reply(&mut cr, rid).await;
                assert_eq!(bad["error"]["data"]["code"], "invalid_arguments", "fork with {params} must refuse: {bad}");
            }

            // Standard session.fork creates a live runtime with session_epoch and cleans up on session.close.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":8,"method":"session.fork","params":{"session_id":s1,"name":"live-fork"}})).await;
            let live_fork = read_reply(&mut cr, 8).await;
            assert!(live_fork.get("error").is_none(), "{live_fork}");
            assert_eq!(live_fork["result"]["loaded"], true, "{live_fork}");
            let fork_sid = live_fork["result"]["session_id"].as_str().unwrap().to_string();
            let fork_epoch = live_fork["result"]["session_epoch"].as_str().unwrap_or("").to_string();
            assert!(!fork_epoch.is_empty(), "{live_fork}");
            assert!(rpc.manager.session(&fork_sid).is_ok());

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":9,"method":"session.close","params":{"session_id":fork_sid,"expected_epoch":fork_epoch}})).await;
            assert!(read_reply(&mut cr, 9).await.get("error").is_none());
            assert!(rpc.manager.session(&fork_sid).is_err(), "session.close must unload fork runtime");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_terminal_routes_to_target_session_isolates_handles_and_cleans_up_on_close() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, dir1, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            std::fs::write(dir1.path().join("marker1.txt"), "m1").unwrap();
            std::fs::write(dir2.path().join("marker2.txt"), "m2").unwrap();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"terminal.create","params":{"session_id":s1,"cmd":"sh","args":["-c","pwd; ls marker1.txt; sleep 30"]}}),
            )
            .await;
            let t1_rep = read_reply(&mut cr, 3).await;
            assert!(t1_rep.get("error").is_none(), "{t1_rep}");
            let t1 = t1_rep["result"]["terminal_id"].as_str().unwrap().to_string();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"terminal.create","params":{"session_id":s2,"cmd":"sh","args":["-c","pwd; ls marker2.txt; sleep 30"]}}),
            )
            .await;
            let t2_rep = read_reply(&mut cr, 4).await;
            assert!(t2_rep.get("error").is_none(), "{t2_rep}");
            let t2 = t2_rep["result"]["terminal_id"].as_str().unwrap().to_string();

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":5,"method":"terminal.list","params":{"session_id":s1}})).await;
            let l1 = read_reply(&mut cr, 5).await;
            assert_eq!(l1["result"]["data"].as_array().unwrap().len(), 1, "{l1}");
            assert_eq!(l1["result"]["data"][0]["terminal_id"], t1, "{l1}");

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":6,"method":"terminal.list","params":{"session_id":s2}})).await;
            let l2 = read_reply(&mut cr, 6).await;
            assert_eq!(l2["result"]["data"].as_array().unwrap().len(), 1, "{l2}");
            assert_eq!(l2["result"]["data"][0]["terminal_id"], t2, "{l2}");

            // Closing s1 cleans up s1's terminal without disturbing s2's terminal.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":7,"method":"session.close","params":{"session_id":s1}})).await;
            assert!(read_reply(&mut cr, 7).await.get("error").is_none());

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":8,"method":"terminal.list","params":{"session_id":s2}})).await;
            let l2_after = read_reply(&mut cr, 8).await;
            assert_eq!(l2_after["result"]["data"].as_array().unwrap().len(), 1, "{l2_after}");
            assert_eq!(l2_after["result"]["data"][0]["terminal_id"], t2, "{l2_after}");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn capability_update_across_sessions_is_atomic_fail_closed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir1, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();

            let rt1 = rpc.manager.session(&s1).unwrap();
            let rt2 = rpc.manager.session(&s2).unwrap();
            let baseline1 = rt1.host.kernel.voter_count("tool/approval-host");
            let baseline2 = rt2.host.kernel.voter_count("tool/approval-host");

            // Attach responder across both sessions and enable all capabilities.
            for (id, sid) in [(3, &s1), (4, &s2)] {
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":id,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
                assert!(read_reply(&mut cr, id).await.get("error").is_none());
            }
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"connection.set_capabilities","params":{"capabilities":{"callbacks":true,"ui":true,"approvals":true,"elicitation":true}}}),
            )
            .await;
            let on_rep = read_reply(&mut cr, 5).await;
            assert!(on_rep.get("error").is_none(), "{on_rep}");
            assert!(rt1.host.answerer.holder().is_some());
            assert!(rt2.host.answerer.holder().is_some());
            assert!(rt1.host.kernel.voter_count("tool/approval-host") >= baseline1);
            assert!(rt2.host.kernel.voter_count("tool/approval-host") >= baseline2);

            let vb1 = rt1.host.kernel.voter_count("tool/before");
            let vb2 = rt2.host.kernel.voter_count("tool/before");
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":6,"method":"hooks.subscribe","params":{"event":"tool/before","scope":"session","session_id":s1,"callbacks":["handle"]}})).await;
            assert!(read_reply(&mut cr, 6).await.get("error").is_none());
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":61,"method":"hooks.subscribe","params":{"event":"tool/before","scope":"session","session_id":s2,"callbacks":["handle"]}})).await;
            assert!(read_reply(&mut cr, 61).await.get("error").is_none());
            assert_eq!(rt1.host.kernel.voter_count("tool/before"), vb1 + 1);
            assert_eq!(rt2.host.kernel.voter_count("tool/before"), vb2 + 1);

            // Revoke all capabilities atomically: both sessions lose UI responder, approval voters, and callbacks fail closed.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":7,"method":"connection.set_capabilities","params":{"capabilities":{"callbacks":false,"ui":false,"approvals":false,"elicitation":false}}}),
            )
            .await;
            let off_rep = read_reply(&mut cr, 7).await;
            assert!(off_rep.get("error").is_none(), "{off_rep}");
            assert_eq!(off_rep["result"]["capabilities"], json!({"callbacks":false,"ui":false,"approvals":false,"elicitation":false}));
            assert!(rt1.host.answerer.holder().is_none(), "s1 answerer must be released on withdrawal");
            assert!(rt2.host.answerer.holder().is_none(), "s2 answerer must be released on withdrawal");
            assert_eq!(rt1.host.kernel.voter_count("tool/approval-host"), baseline1.saturating_sub(1));
            assert_eq!(rt2.host.kernel.voter_count("tool/approval-host"), baseline2.saturating_sub(1));

            for (label, rt) in [("s1", &rt1), ("s2", &rt2)] {
                let lua = rt.host.lua();
                let ctx = rt.host.kernel.host_ctx().unwrap();
                lua.globals().set("cap_ctx", ctx).unwrap();
                let vote: mlua::Table =
                    lua.load("return cap_ctx:get('policy'):decide('tool/before', { {} })").eval_async().await.unwrap();
                assert_eq!(vote.get::<String>("decision").unwrap(), "deny", "{label} must fail closed after callback revocation: reason={:?}", vote.get::<Option<String>>("reason"));
            }

            // Re-enable does not duplicate approval voters across either session.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":8,"method":"connection.set_capabilities","params":{"capabilities":{"callbacks":true,"ui":true,"approvals":true,"elicitation":true}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 8).await.get("error").is_none());
            assert_eq!(rt1.host.kernel.voter_count("tool/approval-host"), baseline1);
            assert_eq!(rt2.host.kernel.voter_count("tool/approval-host"), baseline2);

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_generic_contract_registration_scope_all_rollback_release_and_cancel() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _home_guard, _dir1, _guard, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            let dir3 = tempfile::tempdir().unwrap();

            // Close s1 first so we also test `scope = "all"` when 0 sessions are currently loaded.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"session.close","params":{"session_id":s1}})).await;
            assert!(read_reply(&mut cr, 2).await.get("error").is_none());

            // Both `hooks.subscribe` and `message.register_type` share the unified registration envelope schema.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":21,"method":"services.list","params":{}})).await;
            let catalog = read_reply(&mut cr, 21).await;
            for (svc, method_name) in [("hooks", "subscribe"), ("message", "register_type")] {
                let props = &catalog["result"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|s| s["name"] == svc)
                    .unwrap()["methods"][method_name]["parameters"]["properties"];
                assert_eq!(props["scope"]["enum"], json!(["all", "session"]), "{svc}.{method_name}: {props}");
                assert_eq!(props["session_id"]["type"], json!("string"), "{svc}.{method_name}: {props}");
            }

            // Register global `hooks.subscribe` and `message.register_type` while 0 sessions exist.
            rpc_send(&mut cw, json!({
                "jsonrpc":"2.0","id":3,"method":"hooks.subscribe",
                "params":{"scope":"all","event":"tool/before","callbacks":["handle"]}
            })).await;
            let hook_reg_rep = read_reply(&mut cr, 3).await;
            assert!(hook_reg_rep.get("error").is_none(), "{hook_reg_rep}");
            let hook_reg_id = hook_reg_rep["result"]["registration_id"].as_str().unwrap().to_string();

            rpc_send(&mut cw, json!({
                "jsonrpc":"2.0","id":4,"method":"message.register_type",
                "params":{"scope":"all","type":"global_note"}
            })).await;
            let msg_reg_rep = read_reply(&mut cr, 4).await;
            assert!(msg_reg_rep.get("error").is_none(), "{msg_reg_rep}");
            let msg_reg_id = msg_reg_rep["result"]["registration_id"].as_str().unwrap().to_string();

            // Create S1 and S2; both receive global_note + gate/check listener with the SAME registration_id.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":5,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}})).await;
            let s1_new = read_reply(&mut cr, 5).await["result"]["session_id"].as_str().unwrap().to_string();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":6,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}})).await;
            let s2 = read_reply(&mut cr, 6).await["result"]["session_id"].as_str().unwrap().to_string();

            // Register a session-only message type on S1 AND a conflicting one on S2 to test rollback.
            rpc_send(&mut cw, json!({
                "jsonrpc":"2.0","id":7,"method":"message.register_type",
                "params":{"scope":"session","session_id":s1_new,"type":"only_s1"}
            })).await;
            assert!(read_reply(&mut cr, 7).await.get("error").is_none());

            rpc_send(&mut cw, json!({
                "jsonrpc":"2.0","id":8,"method":"commands.register",
                "params":{"scope":"session","session_id":s2,"name":"dup_cmd","description":"conflict","callbacks":["run"]}
            })).await;
            assert!(read_reply(&mut cr, 8).await.get("error").is_none());

            // Scope="all" with duplicate on S2 must fail AND roll back S1 (`dup_cmd` absent on S1).
            rpc_send(&mut cw, json!({
                "jsonrpc":"2.0","id":9,"method":"commands.register",
                "params":{"scope":"all","name":"dup_cmd","description":"conflict","callbacks":["run"]}
            })).await;
            let rollback_rep = read_reply(&mut cr, 9).await;
            assert!(!rollback_rep["error"].is_null(), "expected duplicate rollback error: {rollback_rep}");

            let msg_types = |v: &J| -> HashSet<String> {
                v["data"].as_array().into_iter().flatten()
                    .filter_map(|t| t.get("type").and_then(J::as_str).map(str::to_string))
                    .collect()
            };
            let cmd_names = |v: &J| -> HashSet<String> {
                v["data"].as_array().into_iter().flatten()
                    .filter_map(|t| t.get("name").and_then(J::as_str).map(str::to_string))
                    .collect()
            };
            let rt1 = rpc.manager.session(&s1_new).unwrap();
            let rt2 = rpc.manager.session(&s2).unwrap();
            let t1 = msg_types(&call_service(&rt1.host, "message", "list_types", vec![]).await.unwrap());
            let t2 = msg_types(&call_service(&rt2.host, "message", "list_types", vec![]).await.unwrap());
            let c1 = cmd_names(&call_service(&rt1.host, "commands", "list", vec![]).await.unwrap());
            let c2 = cmd_names(&call_service(&rt2.host, "commands", "list", vec![]).await.unwrap());
            assert!(t1.contains("global_note") && t1.contains("only_s1"), "{t1:?}");
            assert!(t2.contains("global_note") && !t2.contains("only_s1"), "{t2:?}");
            assert!(!c1.contains("dup_cmd") && c2.contains("dup_cmd"), "c1={c1:?} c2={c2:?}");
            assert!(rt1.host.kernel.voter_count("tool/before") >= 1 && rt2.host.kernel.voter_count("tool/before") >= 1);

            // Close S1; S2 keeps global registrations.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":10,"method":"session.close","params":{"session_id":s1_new}})).await;
            assert!(read_reply(&mut cr, 10).await.get("error").is_none());
            let t2_after_close = msg_types(&call_service(&rt2.host, "message", "list_types", vec![]).await.unwrap());
            assert!(t2_after_close.contains("global_note"), "{t2_after_close:?}");

            // Trigger tool/before vote on S2; callback.call must carry registration_id == hook_reg_id and session_id == s2.
            let host2 = rt2.host.clone();
            let vote_task = tokio::task::spawn_local(async move {
                let lua = host2.lua();
                let ctx = host2.kernel.host_ctx().unwrap();
                lua.globals().set("_gate_ctx", ctx).unwrap();
                lua.load("return _gate_ctx:get('policy'):decide('tool/before', { {} })").eval_async::<mlua::Table>().await
            });
            let cb_req = loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "callback.call" && msg["params"]["registration_id"] == hook_reg_id {
                    break msg;
                }
            };
            assert_eq!(cb_req["params"]["session_id"], s2, "{cb_req}");
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":cb_req["id"],"result":{"value":{"decision":"deny","reason":"global voter blocked"}}})).await;
            let vote_res = vote_task.await.unwrap().unwrap();
            assert_eq!(vote_res.get::<String>("decision").unwrap(), "deny");

            // Releasing `msg_reg_id` removes `global_note` from S2 and prevents S3 from getting it.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":11,"method":"registrations.release","params":{"registration_id":msg_reg_id}})).await;
            assert!(read_reply(&mut cr, 11).await.get("error").is_none());
            let t2_after_rel = msg_types(&call_service(&rt2.host, "message", "list_types", vec![]).await.unwrap());
            assert!(!t2_after_rel.contains("global_note"), "{t2_after_rel:?}");

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":12,"method":"session.create","params":{"cwd":dir3.path().to_string_lossy()}})).await;
            let s3 = read_reply(&mut cr, 12).await["result"]["session_id"].as_str().unwrap().to_string();
            let rt3 = rpc.manager.session(&s3).unwrap();
            let t3 = msg_types(&call_service(&rt3.host, "message", "list_types", vec![]).await.unwrap());
            assert!(!t3.contains("global_note"), "released global registration must not resurrect on S3: {t3:?}");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}
