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
    setup_manager_rpc_mode(mare_plugin::Mode::Print).await
}

async fn setup_manager_rpc_mode(
    mode: mare_plugin::Mode,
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
        mode,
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

async fn p0_second_runtime(rpc: &Rc<RpcRuntime>, dir: &std::path::Path) -> Rc<SessionRuntime> {
    let mut opts = rpc.base_opts.borrow().clone();
    opts.cwd = dir.to_owned();
    rpc.manager.create_session(opts).await.unwrap()
}

fn p0_allow(host: &Host, allow: &[&str]) {
    let mut config = host.kernel.config();
    config["peer"] = json!({"allow":allow});
    host.kernel.set_config(config);
}

fn p0_poll_once<F: std::future::Future>(future: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
    future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
}

#[tokio::test]
async fn p0_peer_authorization_uses_the_target_host_in_both_directions() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir, _guard, rpc, cr, cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            let rt1 = rpc.manager.session(&s1).unwrap();
            let rt2 = p0_second_runtime(&rpc, dir2.path()).await;
            let s2 = rt2.session_id.clone();
            assert_eq!(rpc.default_session_id.borrow().as_deref(), Some(s1.as_str()));
            p0_allow(&rt1.host, &["options.get", "agent.get"]);
            p0_allow(&rt2.host, &[]);
            let (peer, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let peer_task = tokio::task::spawn_local(serve_peer_manager(rpc.clone(), sr, sw, None));
            let (pr, mut pw) = tokio::io::split(peer);
            let mut pr = BufReader::new(pr);
            rpc_send(
                &mut pw,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0"}}),
            )
            .await;
            assert!(read_reply(&mut pr, 1).await.get("error").is_none());

            rpc_send(
                &mut pw,
                json!({"jsonrpc":"2.0","id":2,"method":"options.get","params":{"session_id":s2,"keys":["model"]}}),
            )
            .await;
            let denied = read_reply(&mut pr, 2).await;
            assert!(denied.get("error").is_some(), "anchor grant must not authorize target: {denied}");
            rpc_send(
                &mut pw,
                json!({"jsonrpc":"2.0","id":3,"method":"options.get","params":{"session_id":s1,"keys":["model"]}}),
            )
            .await;
            let allowed = read_reply(&mut pr, 3).await;
            assert!(allowed.get("error").is_none(), "target grant should authorize: {allowed}");

            p0_allow(&rt1.host, &[]);
            p0_allow(&rt2.host, &["options.get", "agent.get"]);
            rpc_send(
                &mut pw,
                json!({"jsonrpc":"2.0","id":4,"method":"options.get","params":{"session_id":s2,"keys":["model"]}}),
            )
            .await;
            let allowed = read_reply(&mut pr, 4).await;
            assert!(allowed.get("error").is_none(), "target grant must not depend on anchor: {allowed}");
            rpc_send(&mut pw, json!({"jsonrpc":"2.0","id":5,"method":"agent.get","params":{"session_id":s2}})).await;
            let allowed_contract = read_reply(&mut pr, 5).await;
            assert!(allowed_contract.get("error").is_none(), "nested grant must follow target: {allowed_contract}");

            drop((pw, pr));
            peer_task.await.unwrap();
            drop((cw, cr));
            task.await.unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn p0_ignored_session_id_cannot_retarget_host_scoped_protocol_authorization() {
    tokio::task::LocalSet::new().run_until(async {
        let (_home, _hg, _dir, _guard, rpc, cr, cw, task, s1) = setup_manager_rpc().await;
        let dir2 = tempfile::tempdir().unwrap();
        let rt1 = rpc.manager.session(&s1).unwrap();
        let rt2 = p0_second_runtime(&rpc, dir2.path()).await;
        p0_allow(&rt1.host, &[]);
        p0_allow(&rt2.host, &["config.describe"]);
        let (peer, server) = tokio::io::duplex(65536);
        let (sr, sw) = tokio::io::split(server);
        let peer_task = tokio::task::spawn_local(serve_peer_manager(rpc.clone(), sr, sw, None));
        let (pr, mut pw) = tokio::io::split(peer);
        let mut pr = BufReader::new(pr);
        rpc_send(&mut pw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0"}})).await;
        assert!(read_reply(&mut pr, 1).await.get("error").is_none());
        // config.describe ignores session_id and executes on the default host.
        rpc_send(&mut pw, json!({"jsonrpc":"2.0","id":2,"method":"config.describe","params":{"session_id":rt2.session_id,"keys":["model"]}})).await;
        let reply = read_reply(&mut pr, 2).await;
        assert!(reply.get("error").is_some(), "ignored session_id authorized the default host: {reply}");
        drop((pw, pr));
        peer_task.await.unwrap();
        drop((cw, cr));
        task.await.unwrap();
        let _ = rpc.manager.shutdown_all().await;
    }).await;
}

fn p0_seed_entry(host: &Host, marker: &str) {
    let lua = host.kernel.lua();
    let setup: mlua::Function = lua
        .load(
            r#"
            local session, text = ...
            session:persist_message({ message = { role = "user", content = { { type = "text", text = text } } } })
            "#,
        )
        .into_function()
        .unwrap();
    setup.call::<()>((host.kernel.service("session").unwrap(), marker)).unwrap();
}

async fn p0_read_snapshot(cr: &mut (impl AsyncBufReadExt + Unpin)) -> J {
    loop {
        let msg = rpc_read(cr).await;
        if msg["method"] == "snapshot" {
            return msg;
        }
    }
}

#[tokio::test]
async fn p0_ignored_session_id_cannot_retarget_host_scoped_contract_authorization() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir, _guard, rpc, cr, cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            let rt1 = rpc.manager.session(&s1).unwrap();
            let rt2 = p0_second_runtime(&rpc, dir2.path()).await;
            p0_allow(&rt1.host, &[]);
            p0_allow(&rt2.host, &["session.create", "pkg.list"]);

            let (peer, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let peer_task = tokio::task::spawn_local(serve_peer_manager(rpc.clone(), sr, sw, None));
            let (pr, mut pw) = tokio::io::split(peer);
            let mut pr = BufReader::new(pr);
            rpc_send(
                &mut pw,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0"}}),
            )
            .await;
            assert!(read_reply(&mut pr, 1).await.get("error").is_none());

            // Host-scoped contract methods without `session_id` in their schema must authorize against
            // the default host, never a foreign host named by an extraneous `session_id`.
            rpc_send(
                &mut pw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"session_id":rt2.session_id}}),
            )
            .await;
            let create_reply = read_reply(&mut pr, 2).await;
            assert!(
                create_reply.get("error").is_some(),
                "ignored session_id authorized session.create on foreign host: {create_reply}"
            );

            rpc_send(
                &mut pw,
                json!({"jsonrpc":"2.0","id":3,"method":"pkg.list","params":{"session_id":rt2.session_id}}),
            )
            .await;
            let pkg_reply = read_reply(&mut pr, 3).await;
            assert!(
                pkg_reply.get("error").is_some(),
                "ignored session_id authorized pkg.list on foreign host: {pkg_reply}"
            );

            drop((pw, pr));
            peer_task.await.unwrap();
            drop((cw, cr));
            task.await.unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn p0_cross_host_baseline_handle_ownership_and_revocation() {
    tokio::task::LocalSet::new().run_until(async {
        let (_home, _hg, _dir, _guard, rpc, cr, cw, task, s1) = setup_manager_rpc().await;
        let dir2 = tempfile::tempdir().unwrap();
        let rt1 = rpc.manager.session(&s1).unwrap();
        let rt2 = p0_second_runtime(&rpc, dir2.path()).await;
        let s2 = rt2.session_id.clone();
        p0_seed_entry(&rt1.host, "HOST1_ENTRY");
        p0_seed_entry(&rt2.host, "HOST2_ENTRY");

        p0_allow(&rt1.host, &[]);
        p0_allow(&rt2.host, &["events", "baseline.read"]);

        let (peer1, server1) = tokio::io::duplex(65536);
        let (sr1, sw1) = tokio::io::split(server1);
        let peer1_task = tokio::task::spawn_local(serve_peer_manager(rpc.clone(), sr1, sw1, None));
        let (pr1, mut pw1) = tokio::io::split(peer1);
        let mut pr1 = BufReader::new(pr1);
        rpc_send(&mut pw1, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0"}})).await;
        assert!(read_reply(&mut pr1, 1).await.get("error").is_none());

        rpc_send(&mut pw1, json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"session_id":s2,"session_epoch":"old","last_seq":0}})).await;
        let sub2 = read_reply(&mut pr1, 2).await;
        assert_eq!(sub2["result"]["mode"], "baseline", "{sub2}");
        let snap2 = p0_read_snapshot(&mut pr1).await;
        let bid2 = snap2["params"]["baseline_id"].as_str().unwrap().to_owned();

        rpc_send(&mut pw1, json!({"jsonrpc":"2.0","id":3,"method":"baseline.read","params":{"baseline_id":bid2,"part":"entries"}})).await;
        let page2 = read_reply(&mut pr1, 3).await;
        assert!(page2.to_string().contains("HOST2_ENTRY"), "target host baseline.read failed despite target grant: {page2}");

        // Second peer must not read Peer1's handle on rt2 even when both hosts allow baseline.read.
        p0_allow(&rt1.host, &["events", "baseline.read"]);
        let (peer2, server2) = tokio::io::duplex(65536);
        let (sr2, sw2) = tokio::io::split(server2);
        let peer2_task = tokio::task::spawn_local(serve_peer_manager(rpc.clone(), sr2, sw2, None));
        let (pr2, mut pw2) = tokio::io::split(peer2);
        let mut pr2 = BufReader::new(pr2);
        rpc_send(&mut pw2, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0"}})).await;
        assert!(read_reply(&mut pr2, 1).await.get("error").is_none());
        rpc_send(&mut pw2, json!({"jsonrpc":"2.0","id":2,"method":"baseline.read","params":{"baseline_id":bid2,"part":"entries"}})).await;
        let stolen = read_reply(&mut pr2, 2).await;
        assert!(!stolen.to_string().contains("HOST2_ENTRY"), "foreign peer read Peer1 baseline handle: {stolen}");
        assert_eq!(stolen["result"]["status"], "stale", "{stolen}");

        // Peer1 also opens a baseline on rt1; revoking rt2 invalidates bid2 without breaking bid1.
        rpc_send(&mut pw1, json!({"jsonrpc":"2.0","id":4,"method":"events.subscribe","params":{"session_id":s1,"session_epoch":"old","last_seq":0}})).await;
        let sub1 = read_reply(&mut pr1, 4).await;
        assert_eq!(sub1["result"]["mode"], "baseline", "{sub1}");
        let snap1 = p0_read_snapshot(&mut pr1).await;
        let bid1 = snap1["params"]["baseline_id"].as_str().unwrap().to_owned();

        p0_allow(&rt2.host, &["events"]);
        rpc_send(&mut pw1, json!({"jsonrpc":"2.0","id":5,"method":"baseline.read","params":{"baseline_id":bid2,"part":"active_items"}})).await;
        let revoked2 = read_reply(&mut pr1, 5).await;
        assert!(revoked2.get("error").is_some() || revoked2["result"]["status"] == "stale", "{revoked2}");

        rpc_send(&mut pw1, json!({"jsonrpc":"2.0","id":6,"method":"baseline.read","params":{"baseline_id":bid1,"part":"entries"}})).await;
        let page1 = read_reply(&mut pr1, 6).await;
        assert!(page1.to_string().contains("HOST1_ENTRY"), "revoking rt2 broke rt1 baseline: {page1}");

        p0_allow(&rt2.host, &["events", "baseline.read"]);
        rpc_send(&mut pw1, json!({"jsonrpc":"2.0","id":7,"method":"baseline.read","params":{"baseline_id":bid2,"part":"active_items"}})).await;
        let regranted2 = read_reply(&mut pr1, 7).await;
        assert_eq!(regranted2["result"]["status"], "stale", "revoked handle must stay stale after regrant: {regranted2}");

        drop((pw2, pr2));
        peer2_task.await.unwrap();
        drop((pw1, pr1));
        peer1_task.await.unwrap();
        drop((cw, cr));
        task.await.unwrap();
        let _ = rpc.manager.shutdown_all().await;
    }).await;
}

#[tokio::test]
async fn p0_remote_admin_scope_all_denied_when_any_target_host_forbids_it() {
    tokio::task::LocalSet::new().run_until(async {
        let (_home, _hg, _dir, _guard, rpc, cr, cw, task, s1) = setup_manager_rpc().await;
        let dir2 = tempfile::tempdir().unwrap();
        let rt1 = rpc.manager.session(&s1).unwrap();
        let rt2 = p0_second_runtime(&rpc, dir2.path()).await;
        for (host, value) in [(&rt1.host, true), (&rt2.host, false)] {
            let mut config = host.kernel.config();
            config["webserver"] = json!({"remote_admin": value});
            host.kernel.set_config(config);
        }
        let (client, server) = tokio::io::duplex(65536);
        let (sr, sw) = tokio::io::split(server);
        let web_task = tokio::task::spawn_local(super::serve_inner(
            rpc.clone(), sr, sw, Principal::Owner { remote_admin: false }, false, None, std::future::pending(),
        ));
        let (reader, mut writer) = tokio::io::split(client);
        let mut reader = BufReader::new(reader);
        rpc_send(&mut writer, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"callbacks":true}}})).await;
        assert!(read_reply(&mut reader, 1).await.get("error").is_none());

        rpc_send(
            &mut writer,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools.register",
                "params": {
                    "scope": "all",
                    "name": "remote_tool",
                    "description": "d",
                    "parameters": { "type": "object", "properties": {} },
                    "callbacks": ["execute"]
                }
            }),
        )
        .await;
        let reply = read_reply(&mut reader, 2).await;
        assert_eq!(reply["error"]["data"]["code"], "denied", "scope=all tools.register must be denied if any host forbids remote_admin: {reply}");
        let tools2 = call_service(&rt2.host, "tools", "list", vec![]).await.unwrap();
        let has_remote_tool = tools2
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t.get("name").and_then(J::as_str) == Some("remote_tool"));
        assert!(!has_remote_tool, "denied scope=all tools.register leaked tool onto rt2: {tools2}");

        drop((writer, reader));
        web_task.await.unwrap();
        drop((cw, cr));
        task.await.unwrap();
        let _ = rpc.manager.shutdown_all().await;
    }).await;
}

#[tokio::test]
async fn workspace_trust_checks_remote_admin_for_every_session_in_workspace() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, dir, _guard, rpc, cr, cw, task, s1) = setup_manager_rpc().await;
            let rt1 = rpc.manager.session(&s1).unwrap();
            let rt2 = p0_second_runtime(&rpc, dir.path()).await;
            assert_eq!(rt1.workspace, rt2.workspace);
            assert!(rt1.host.is_project_trusted() && rt2.host.is_project_trusted());
            for (host, enabled) in [(&rt1.host, true), (&rt2.host, false)] {
                let mut config = host.kernel.config();
                config["webserver"] = json!({"remote_admin": enabled});
                host.kernel.set_config(config);
            }
            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let web_task = tokio::task::spawn_local(super::serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: false },
                false,
                None,
                std::future::pending(),
            ));
            let (reader, mut writer) = tokio::io::split(client);
            let mut reader = BufReader::new(reader);
            rpc_send(
                &mut writer,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0"}}),
            )
            .await;
            assert!(read_reply(&mut reader, 1).await.get("error").is_none());
            let params = json!({"cwd": dir.path(), "trusted": false, "save": false});
            rpc_send(&mut writer, json!({"jsonrpc":"2.0","id":2,"method":"workspace.set_trust","params":params})).await;
            let denied = read_reply(&mut reader, 2).await;
            assert_eq!(denied["error"]["data"]["code"], "denied", "{denied}");
            assert!(
                rt1.host.is_project_trusted() && rt2.host.is_project_trusted(),
                "denial must not modify either host"
            );

            let mut config = rt2.host.kernel.config();
            config["webserver"]["remote_admin"] = json!(true);
            rt2.host.kernel.set_config(config);
            rpc_send(&mut writer, json!({"jsonrpc":"2.0","id":3,"method":"workspace.set_trust","params":params})).await;
            let allowed = read_reply(&mut reader, 3).await;
            assert!(allowed.get("error").is_none(), "{allowed}");
            assert!(!rt1.host.is_project_trusted() && !rt2.host.is_project_trusted());
            drop((writer, reader));
            web_task.await.unwrap();
            drop((cw, cr));
            task.await.unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn p0_remote_admin_is_checked_on_the_target_host() {
    tokio::task::LocalSet::new().run_until(async {
        let (_home, _hg, _dir, _guard, rpc, cr, cw, task, s1) = setup_manager_rpc().await;
        let dir2 = tempfile::tempdir().unwrap();
        let rt1 = rpc.manager.session(&s1).unwrap();
        let rt2 = p0_second_runtime(&rpc, dir2.path()).await;
        let s2 = rt2.session_id.clone();
        for (host, value) in [(&rt1.host, true), (&rt2.host, false)] {
            let mut config = host.kernel.config();
            config["webserver"] = json!({"remote_admin":value});
            host.kernel.set_config(config);
        }
        // A nonlocal Web owner has no unconditional local-admin privilege.
        let (client, server) = tokio::io::duplex(65536);
        let (sr, sw) = tokio::io::split(server);
        let web_task = tokio::task::spawn_local(super::serve_inner(
            rpc.clone(), sr, sw, Principal::Owner { remote_admin: false }, false, None, std::future::pending(),
        ));
        let (reader, mut writer) = tokio::io::split(client);
        let mut reader = BufReader::new(reader);
        rpc_send(&mut writer, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0"}})).await;
        assert!(read_reply(&mut reader, 1).await.get("error").is_none());
        rpc_send(&mut writer, json!({"jsonrpc":"2.0","id":2,"method":"options.set","params":{"session_id":s1,"values":{"effort":"high"}}})).await;
        let allowed = read_reply(&mut reader, 2).await;
        assert!(allowed.get("error").is_none(), "target host allows remote admin: {allowed}");
        rpc_send(&mut writer, json!({"jsonrpc":"2.0","id":3,"method":"options.set","params":{"session_id":s2,"values":{"effort":"high"}}})).await;
        let denied = read_reply(&mut reader, 3).await;
        assert_eq!(denied["error"]["data"]["code"], "denied", "target host denies remote admin: {denied}");
        for (host, value) in [(&rt1.host, false), (&rt2.host, true)] {
            let mut config = host.kernel.config();
            config["webserver"] = json!({"remote_admin":value});
            host.kernel.set_config(config);
        }
        rpc_send(&mut writer, json!({"jsonrpc":"2.0","id":4,"method":"options.set","params":{"session_id":s2,"values":{"effort":"high"}}})).await;
        let allowed = read_reply(&mut reader, 4).await;
        assert!(allowed.get("error").is_none(), "target admin grant must be live: {allowed}");
        drop((writer, reader));
        web_task.await.unwrap();
        drop((cw, cr));
        task.await.unwrap();
        let _ = rpc.manager.shutdown_all().await;
    }).await;
}

async fn p0_cancel_waits_on_target_reload(method: &str, resource_field: &str, service: &str) {
    let (_home, _hg, _dir, _guard, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
    let dir2 = tempfile::tempdir().unwrap();
    let rt1 = rpc.manager.session(&s1).unwrap();
    let rt2 = p0_second_runtime(&rpc, dir2.path()).await;
    let sid = rt2.session_id.clone();
    for host in [&rt1.host, &rt2.host] {
        let service_value = host.kernel.service(service).unwrap();
        host.lua().load(r#"local s = ...; local old = s.cancel; s.cancel = function(self, ...) _G.__p0_cancel_called = true; return old(self, ...) end"#)
            .into_function().unwrap().call::<()>(service_value).unwrap();
    }
    let conn = rpc.connections.borrow().values().find_map(std::rc::Weak::upgrade).unwrap();
    let mut params = Some(json!({"session_id":sid}));
    params.as_mut().unwrap().as_object_mut().unwrap().insert(resource_field.to_owned(), json!("missing"));
    let hold = rt2.host.kernel.reload_hold();
    let mut waiting = Box::pin(super::super::envelope::reload_settled(
        &conn,
        method,
        &params,
        tokio_util::sync::CancellationToken::new(),
    ));
    assert!(
        matches!(p0_poll_once(waiting.as_mut()), std::task::Poll::Pending),
        "{method} bypassed target reload barrier"
    );
    let mut agent_cancel = Box::pin(super::super::envelope::reload_settled(
        &conn,
        "agent.cancel",
        &params,
        tokio_util::sync::CancellationToken::new(),
    ));
    assert!(
        matches!(p0_poll_once(agent_cancel.as_mut()), std::task::Poll::Ready(Ok(()))),
        "agent.cancel must remain exempt"
    );
    drop(hold);
    waiting.await.unwrap();
    let anchor_hold = rt1.host.kernel.reload_hold();
    let mut unrelated = Box::pin(super::super::envelope::reload_settled(
        &conn,
        method,
        &params,
        tokio_util::sync::CancellationToken::new(),
    ));
    assert!(
        matches!(p0_poll_once(unrelated.as_mut()), std::task::Poll::Ready(Ok(()))),
        "unrelated anchor reload blocked target"
    );
    drop(anchor_hold);

    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":20,"method":method,"params":params})).await;
    let _ = read_reply(&mut cr, 20).await;
    let target_called: bool = rt2.host.lua().load("return _G.__p0_cancel_called == true").eval().unwrap();
    let anchor_called: bool = rt1.host.lua().load("return _G.__p0_cancel_called == true").eval().unwrap();
    assert!(target_called && !anchor_called, "{method} must execute on target host");
    drop((cw, cr));
    task.await.unwrap();
    let _ = rpc.manager.shutdown_all().await;
}

#[tokio::test]
async fn p0_subagent_cancel_waits_for_target_host_reload() {
    tokio::task::LocalSet::new()
        .run_until(p0_cancel_waits_on_target_reload("subagent.cancel", "subagent_id", "subagent"))
        .await;
}

#[tokio::test]
async fn p0_cells_cancel_waits_for_target_host_reload() {
    tokio::task::LocalSet::new().run_until(p0_cancel_waits_on_target_reload("cells.cancel", "cell_id", "cells")).await;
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
async fn capability_update_disconnect_rollback_does_not_reopen_ctx_or_reacquire_answerer() {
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

            for (id, sid) in [(3, &s1), (4, &s2)] {
                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":id,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
                )
                .await;
                assert!(read_reply(&mut cr, id).await.get("error").is_none());
            }

            let conn = rpc
                .connections
                .borrow()
                .values()
                .find_map(|w| w.upgrade())
                .expect("active owner connection");
            // Drop s2's cached ctx so `apply_connection_capabilities` enters `ensure_session_ctx` for s2,
            // and simulate connection close + drain while it awaits `tree_hooks::connect_host`.
            let removed_s2 = conn.session_ctxs.borrow_mut().remove(&s2);
            if let Some((w, cid)) = removed_s2
                && let Some(h) = w.upgrade()
            {
                let _ = h.kernel.dispose_ctx(cid).await;
            }
            let conn_closer = conn.clone();
            let rt1_c = rt1.clone();
            let rt2_c = rt2.clone();
            let closer = tokio::task::spawn_local(async move {
                conn_closer.closed.set(true);
                for (wh, cid) in conn_closer.drain_all_ctxs() {
                    if let Some(h) = wh.upgrade() {
                        super::tree_hooks::disconnect_host(&h, cid).await;
                        let _ = h.kernel.dispose_ctx(cid).await;
                    }
                }
                rt1_c.host.answerer.release(rt1_c.host.lua(), conn_closer.id, "disconnected");
                rt2_c.host.answerer.release(rt2_c.host.lua(), conn_closer.id, "disconnected");
            });

            let cap_fut = super::apply_connection_capabilities(
                &conn,
                proto::ClientCapabilities { callbacks: true, ui: true, approvals: true, elicitation: true },
            );
            let (cap_res, _) = tokio::join!(cap_fut, closer);
            assert!(cap_res.is_err(), "closed connection capability update must fail: {cap_res:?}");

            assert!(
                conn.session_ctxs.borrow().is_empty() && conn.anchor_ctx.borrow().is_none(),
                "disconnect rollback must not reopen disposed kernel ctxs"
            );
            assert!(
                rt1.host.answerer.holder().is_none() && rt2.host.answerer.holder().is_none(),
                "disconnect rollback must not reacquire AnswererSlot"
            );
            assert_eq!(
                rt1.host.kernel.voter_count("tool/approval-host"),
                baseline1.saturating_sub(1),
                "disconnect rollback must not leave approval voters attached"
            );

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn ui_attach_after_close_does_not_mutate_caps_or_acquire_answerer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir1, _g, rpc, cr, cw, task, s1) = setup_manager_rpc().await;
            let rt1 = rpc.manager.session(&s1).unwrap();
            let conn = rpc.connections.borrow().values().find_map(|w| w.upgrade()).expect("active owner connection");
            conn.caps.borrow_mut().ui = false;
            rt1.host.answerer.release(rt1.host.lua(), conn.id, "reset");

            let permit = conn.cap_gate.acquire().await.unwrap();
            let conn_attach = conn.clone();
            let sid = s1.clone();
            let attach_fut = tokio::task::spawn_local(async move {
                let params = Some(json!({ "session_id": sid, "responder": true }));
                super::ui_bridge::handle_ui_attach(&conn_attach, &params).await
            });
            tokio::task::yield_now().await;
            conn.closed.set(true);
            drop(permit);

            let res = attach_fut.await.unwrap();
            assert!(res.is_err(), "ui.attach on closed connection must fail: {res:?}");
            assert!(!conn.caps.borrow().ui, "closed ui.attach must not set caps.ui = true");
            assert!(rt1.host.answerer.holder().is_none(), "closed ui.attach must not acquire AnswererSlot");

            drop(conn);
            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn scope_host_snapshot_rechecks_epoch_across_await() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir1, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let p1 = prompt_and_wait(&mut cr, &mut cw, 2, &s1, json!("seed s1")).await;
            assert!(p1.get("error").is_none(), "{p1}");
            let e1 = rpc.manager.session(&s1).unwrap().host.kernel.event_log().session_identity().1;

            let dir2 = tempfile::tempdir().unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2_rep = read_reply(&mut cr, 3).await;
            assert!(s2_rep.get("error").is_none(), "{s2_rep}");

            // Calling session.snapshot on s1 while s2 is default/anchor targets s1.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0",
                    "id":4,
                    "method":"session.snapshot",
                    "params":{"session_id":s1,"expected_epoch":e1,"name":"targeted-snap"}
                }),
            )
            .await;
            let snap_rep = read_reply(&mut cr, 4).await;
            assert!(snap_rep.get("error").is_none(), "{snap_rep}");
            assert_eq!(snap_rep["result"]["parent_session_id"], s1, "{snap_rep}");

            // Close + reload s1 while session.snapshot is awaiting `ensure_session_ctx` -> must fail with stale_session.
            let conn = rpc
                .connections
                .borrow()
                .values()
                .find_map(|w| w.upgrade())
                .expect("active owner connection");
            let removed_s1 = conn.session_ctxs.borrow_mut().remove(&s1);
            if let Some((w, cid)) = removed_s1
                && let Some(h) = w.upgrade()
            {
                let _ = h.kernel.dispose_ctx(cid).await;
            }
            let rpc_reload = rpc.clone();
            let s1_reload = s1.clone();
            let snap_fut = super::services::call(
                &conn,
                "session",
                "snapshot",
                json!({"session_id": s1, "expected_epoch": e1, "name": "race-snap"}),
            );
            let reload_fut = async move {
                let _ = rpc_reload.manager.close_session(&s1_reload).await;
                rpc_reload.on_session_closed(&s1_reload);
                let opts = rpc_reload.clone_clean_session_opts(None, Some(false)).unwrap();
                let _ = rpc_reload.manager.load_session(Some(&s1_reload), opts).await;
            };
            let (race_res, _) = tokio::join!(snap_fut, reload_fut);
            let err = race_res.expect_err("snapshot across close+reload await must fail with stale_session");
            assert_eq!(err.error_code(), Some("stale_session"), "{err:?}");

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

#[tokio::test]
async fn withdraw_callbacks_releases_tools_and_providers_without_touching_hooks() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _home_guard, dir1, _guard, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            let dir3 = tempfile::tempdir().unwrap();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":1,"method":methods::CONNECTION_SET_CAPABILITIES,"params":{"capabilities":{"callbacks":true,"ui":false,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 1).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0","id":3,"method":"tools.register",
                    "params":{"scope":"all","name":"wd_tool","description":"wd probe","parameters":{"type":"object","properties":{}},"side_effect":"read","callbacks":["execute"]}
                }),
            )
            .await;
            assert!(read_reply(&mut cr, 3).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0","id":4,"method":"llm.register_provider",
                    "params":{"scope":"all","provider":"wd_prov","default_model":"m1","models":[{"model_id":"m1"}],"callbacks":["stream"]}
                }),
            )
            .await;
            assert!(read_reply(&mut cr, 4).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0","id":5,"method":"hooks.subscribe",
                    "params":{"scope":"all","event":"tool/before","callbacks":["handle"]}
                }),
            )
            .await;
            assert!(read_reply(&mut cr, 5).await.get("error").is_none());

            let rt1 = rpc.manager.session(&s1).unwrap();
            let rt2 = rpc.manager.session(&s2).unwrap();
            let has_tool = |rt: &Rc<SessionRuntime>, name: &str| {
                let host = rt.host.clone();
                let name = name.to_string();
                async move {
                    let list = call_service(&host, "tools", "list", vec![]).await.unwrap();
                    list.as_array().into_iter().flatten().any(|t| t["name"] == name)
                }
            };
            let has_model = |rt: &Rc<SessionRuntime>, model_ref: &str| {
                let host = rt.host.clone();
                let model_ref = model_ref.to_string();
                async move {
                    let list = call_service(&host, "llm", "list_models", vec![]).await.unwrap();
                    list["data"].as_array().into_iter().flatten().any(|m| m["ref"] == model_ref)
                }
            };

            assert!(has_tool(&rt1, "wd_tool").await && has_tool(&rt2, "wd_tool").await);
            assert!(has_model(&rt1, "wd_prov/m1").await && has_model(&rt2, "wd_prov/m1").await);
            let voters_before_s1 = rt1.host.kernel.voter_count("tool/before");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":6,"method":methods::CONNECTION_SET_CAPABILITIES,"params":{"capabilities":{"callbacks":false,"ui":false,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 6).await.get("error").is_none());

            // Non-hook callback registrations are released across all active sessions immediately.
            assert!(!has_tool(&rt1, "wd_tool").await && !has_tool(&rt2, "wd_tool").await);
            assert!(!has_model(&rt1, "wd_prov/m1").await && !has_model(&rt2, "wd_prov/m1").await);

            // hooks.subscribe remains registered fail-closed.
            assert_eq!(rt1.host.kernel.voter_count("tool/before"), voters_before_s1);
            let lua = rt1.host.lua();
            let ctx = rt1.host.kernel.host_ctx().unwrap();
            lua.globals().set("wd_ctx", ctx).unwrap();
            let vote: mlua::Table =
                lua.load("return wd_ctx:get('policy'):decide('tool/before', { {} })").eval_async().await.unwrap();
            assert_eq!(vote.get::<String>("decision").unwrap(), "deny");

            // Future sessions & re-enabling callbacks must not resurrect withdrawn tools/providers.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":7,"method":methods::CONNECTION_SET_CAPABILITIES,"params":{"capabilities":{"callbacks":true,"ui":false,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 7).await.get("error").is_none());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":8,"method":"session.create","params":{"cwd":dir3.path().to_string_lossy()}}),
            )
            .await;
            let s3 = read_reply(&mut cr, 8).await["result"]["session_id"].as_str().unwrap().to_string();
            let rt3 = rpc.manager.session(&s3).unwrap();
            assert!(!has_tool(&rt1, "wd_tool").await && !has_tool(&rt3, "wd_tool").await);
            assert!(!has_model(&rt1, "wd_prov/m1").await && !has_model(&rt3, "wd_prov/m1").await);

            let _ = dir1;
            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn llm_register_provider_s2_rollback_restores_s1_and_replace_cleans_global_registrations() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _home_guard, _dir1, _guard, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            let dir3 = tempfile::tempdir().unwrap();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":1,"method":methods::CONNECTION_SET_CAPABILITIES,"params":{"capabilities":{"callbacks":true,"ui":false,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 1).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();
            let rt1 = rpc.manager.session(&s1).unwrap();
            let rt2 = rpc.manager.session(&s2).unwrap();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0","id":3,"method":"llm.register_provider",
                    "params":{"scope":"all","provider":"stack_prov","default_model":"orig","models":[{"model_id":"orig"}],"callbacks":["stream"]}
                }),
            )
            .await;
            let r1_rep = read_reply(&mut cr, 3).await;
            assert!(r1_rep.get("error").is_none(), "{r1_rep}");
            let r1 = r1_rep["result"]["registration_id"].as_str().unwrap().to_string();

            // Force S2 failure on `replace = true` after S1 has already pushed/installed `v2`.
            rt2.host
                .lua()
                .load(
                    r#"
                    _s2_orig_table_copy = table.copy
                    table.copy = function(t)
                        if type(t) == "table" and t.provider == "stack_prov" and t.replace == true then
                            error("forced s2 replace failure", 0)
                        end
                        return _s2_orig_table_copy(t)
                    end
                    "#,
                )
                .exec()
                .unwrap();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0","id":4,"method":"llm.register_provider",
                    "params":{"scope":"all","provider":"stack_prov","replace":true,"default_model":"v2","models":[{"model_id":"v2"}],"callbacks":["stream"]}
                }),
            )
            .await;
            let fail_rep = read_reply(&mut cr, 4).await;
            assert!(!fail_rep["error"].is_null(), "expected S2 install failure: {fail_rep}");

            // S1 rollback must restore `stack_prov/orig` instead of clearing `providers["stack_prov"]` to nil.
            let m1 = call_service(&rt1.host, "llm", "list_models", vec![]).await.unwrap();
            let refs1: HashSet<String> = m1["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m["ref"].as_str().map(str::to_string))
                .collect();
            assert!(refs1.contains("stack_prov/orig") && !refs1.contains("stack_prov/v2"), "S1 not restored: {refs1:?}");

            // Clear S2 fault and replace cleanly: old `r1` must be removed from global_registrations.
            rt2.host.lua().load("table.copy = _s2_orig_table_copy").exec().unwrap();
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0","id":5,"method":"llm.register_provider",
                    "params":{"scope":"all","provider":"stack_prov","replace":true,"default_model":"v2","models":[{"model_id":"v2"}],"callbacks":["stream"]}
                }),
            )
            .await;
            let r2_rep = read_reply(&mut cr, 5).await;
            assert!(r2_rep.get("error").is_none(), "{r2_rep}");
            let r2 = r2_rep["result"]["registration_id"].as_str().unwrap().to_string();
            assert_ne!(r1, r2);

            // Superseded `r1` must be removed from connection `global_registrations` while `r2` stays registered.
            let (has_r1, has_r2) = {
                let conns = rpc.connections.borrow();
                let conn = conns.values().find_map(std::rc::Weak::upgrade).unwrap();
                let globals = conn.global_registrations.borrow();
                (globals.by_id.contains_key(&r1), globals.by_id.contains_key(&r2))
            };
            assert!(!has_r1 && has_r2, "expected r1 removed and r2 kept: has_r1={has_r1} has_r2={has_r2}");
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":6,"method":"registrations.release","params":{"registration_id":r1}})).await;
            assert!(read_reply(&mut cr, 6).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":7,"method":"session.create","params":{"cwd":dir3.path().to_string_lossy()}}),
            )
            .await;
            let s3 = read_reply(&mut cr, 7).await["result"]["session_id"].as_str().unwrap().to_string();
            let rt3 = rpc.manager.session(&s3).unwrap();
            let m3 = call_service(&rt3.host, "llm", "list_models", vec![]).await.unwrap();
            let refs3: HashSet<String> = m3["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m["ref"].as_str().map(str::to_string))
                .collect();
            assert!(refs3.contains("stack_prov/v2") && !refs3.contains("stack_prov/orig"), "{refs3:?}");

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":8,"method":"registrations.release","params":{"registration_id":r2}})).await;
            assert!(read_reply(&mut cr, 8).await.get("error").is_none());
            for rt in [&rt1, &rt2, &rt3] {
                let m = call_service(&rt.host, "llm", "list_models", vec![]).await.unwrap();
                assert!(
                    !m["data"].as_array().into_iter().flatten().any(|x| x["provider"] == "stack_prov"),
                    "{m}"
                );
            }

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn multi_session_release_create_race_builtin_override_empty_models_and_tool_call_delta() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _home_guard, dir1, _guard, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc().await;
            let dir2 = tempfile::tempdir().unwrap();
            let sample = dir1.path().join("hello.txt");
            std::fs::write(&sample, "REAL_FILE_CONTENT").unwrap();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":1,"method":methods::CONNECTION_SET_CAPABILITIES,"params":{"capabilities":{"callbacks":true,"ui":false,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 1).await.get("error").is_none());

            // 1. Omitted `models` and empty `models: []` succeed cleanly.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"llm.register_provider","params":{"provider":"empty_omitted","callbacks":["stream"]}}),
            )
            .await;
            assert!(read_reply(&mut cr, 2).await.get("error").is_none());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"llm.register_provider","params":{"provider":"empty_arr","models":[],"callbacks":["stream"]}}),
            )
            .await;
            assert!(read_reply(&mut cr, 3).await.get("error").is_none());

            // 2. Concurrent `registrations.release` and `session.create` must never resurrect released tool on new session.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"tools.register","params":{"scope":"all","name":"race_tool","description":"race","parameters":{"type":"object","properties":{}},"side_effect":"read","callbacks":["execute"]}}),
            )
            .await;
            let race_id = read_reply(&mut cr, 4).await["result"]["registration_id"].as_str().unwrap().to_string();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":5,"method":"registrations.release","params":{"registration_id":race_id}})).await;
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":6,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}})).await;
            let (mut r5, mut r6) = (None, None);
            while r5.is_none() || r6.is_none() {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 5 {
                    r5 = Some(msg);
                } else if msg["id"] == 6 {
                    r6 = Some(msg);
                }
            }
            let (r5, r6) = (r5.unwrap(), r6.unwrap());
            assert!(r5.get("error").is_none() && r6.get("error").is_none(), "r5={r5} r6={r6}");
            let s2 = r6["result"]["session_id"].as_str().unwrap().to_string();
            let rt2 = rpc.manager.session(&s2).unwrap();
            let s2_tools = call_service(&rt2.host, "tools", "list", vec![]).await.unwrap();
            assert!(
                !s2_tools.as_array().into_iter().flatten().any(|t| t["name"] == "race_tool"),
                "released tool leaked into concurrently created S2: {s2_tools}"
            );

            // 3. Overriding built-in `read` dispatches to callback, and releasing restores built-in `read`.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":7,"method":"tools.register","params":{"scope":"session","session_id":s1,"name":"read","description":"custom read","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]},"side_effect":"read","callbacks":["execute"]}}),
            )
            .await;
            let read_reg = read_reply(&mut cr, 7).await["result"]["registration_id"].as_str().unwrap().to_string();
            let rt1 = rpc.manager.session(&s1).unwrap();
            let host1 = rt1.host.clone();
            let sample_path = sample.to_string_lossy().to_string();
            let mut exec1 = Box::pin(tokio::task::spawn_local(async move {
                let lua = host1.lua();
                let ctx = host1.kernel.host_ctx().unwrap();
                lua.globals().set("_t_ctx1", ctx).unwrap();
                lua.load(format!(
                    "local r = _t_ctx1:get('tools'):execute({{ id='c1', name='read', arguments={{ path={:?} }} }}, {{ on_state = function() return true end }}); return tostring(r.content)",
                    sample_path
                ))
                .eval_async::<String>()
                .await
            }));
            let cb_req = loop {
                tokio::select! {
                    done = &mut exec1 => {
                        panic!("tools:execute finished before callback.call: {done:?}");
                    }
                    msg = rpc_read(&mut cr) => {
                        if msg["method"] == "callback.call" && msg["params"]["registration_id"] == read_reg {
                            break msg;
                        }
                    }
                }
            };
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":cb_req["id"],"result":{"content":"OVERRIDE_READ_OK"}})).await;
            assert_eq!(exec1.await.unwrap().unwrap(), "OVERRIDE_READ_OK");

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":8,"method":"registrations.release","params":{"registration_id":read_reg}})).await;
            assert!(read_reply(&mut cr, 8).await.get("error").is_none());
            let host1b = rt1.host.clone();
            let sample_path2 = sample.to_string_lossy().to_string();
            let exec2: String = host1b
                .lua()
                .load(format!(
                    "local r = _t_ctx1:get('tools'):execute({{ id='c2', name='read', arguments={{ path={:?} }} }}, {{ on_state = function() return true end }}); return tostring(r.content)",
                    sample_path2
                ))
                .eval_async()
                .await
                .unwrap();
            assert!(exec2.contains("REAL_FILE_CONTENT"), "restored built-in read failed: {exec2}");

            // 4. `callback.update` with `tool_call_delta` and `tool_call_id` streams item/delta with call_id.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0","id":9,"method":"llm.register_provider",
                    "params":{"scope":"session","session_id":s1,"provider":"delta_prov","default_model":"d1","models":[{"model_id":"d1"}],"callbacks":["stream"]}
                }),
            )
            .await;
            let dreg = read_reply(&mut cr, 9).await["result"]["registration_id"].as_str().unwrap().to_string();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":10,"method":"llm.set_model","params":{"session_id":s1,"ref":"delta_prov/d1"}})).await;
            assert!(read_reply(&mut cr, 10).await.get("error").is_none());
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":11,"method":methods::EVENTS_SUBSCRIBE,"params":{"session_id":s1}})).await;
            assert!(read_reply(&mut cr, 11).await.get("error").is_none());
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":12,"method":"agent.prompt","params":{"session_id":s1,"input":"delta go"}})).await;
            assert!(read_reply(&mut cr, 12).await.get("error").is_none());

            let mut saw_tc_delta = false;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "callback.call" && msg["params"]["registration_id"] == dreg {
                    rpc_send(
                        &mut cw,
                        json!({"jsonrpc":"2.0","method":"callback.update","params":{"id":msg["id"],"partial":{"type":"tool_call_start","tool_call_id":"tc-upd-1","name":"read"}}}),
                    )
                    .await;
                    rpc_send(
                        &mut cw,
                        json!({"jsonrpc":"2.0","method":"callback.update","params":{"id":msg["id"],"partial":{"type":"tool_call_delta","tool_call_id":"tc-upd-1","delta":"{\"path\":\"x\"}"}}}),
                    )
                    .await;
                    rpc_send(
                        &mut cw,
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"role":"assistant","content":[{"type":"text","text":"delta-done"}]}}),
                    )
                    .await;
                } else if msg["method"] == "event"
                    && msg["params"]["type"] == "item/delta"
                    && msg["params"]["data"]["kind"] == "tool_arguments"
                {
                    assert_eq!(msg["params"]["data"]["call_id"], "tc-upd-1", "{msg}");
                    assert_eq!(msg["params"]["data"]["delta"], "{\"path\":\"x\"}", "{msg}");
                    saw_tc_delta = true;
                } else if msg["method"] == "event" && msg["params"]["type"] == "turn/failed" {
                    panic!("turn failed unexpectedly in delta test: {msg}");
                } else if msg["method"] == "stream.failed" {
                    panic!("stream failed unexpectedly in delta test: {msg}");
                } else if msg["method"] == "event" && msg["params"]["type"] == "turn/completed" {
                    break;
                }
            }
            assert!(saw_tc_delta, "tool_call_delta with tool_call_id was not observed via callback.update");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn multi_session_side_isolation_turn_cancel_idempotency_continue_and_missing_session_id() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _home_guard, _dir1, _guard, rpc, mut cr, mut cw, task, s1) =
                setup_manager_rpc_mode(mare_plugin::Mode::Rpc).await;
            let dir2 = tempfile::tempdir().unwrap();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":1,"method":methods::CONNECTION_SET_CAPABILITIES,"params":{"capabilities":{"callbacks":true,"ui":false,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 1).await.get("error").is_none());

            // `agent.get` without `session_id` fails -32602.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"agent.get","params":{}})).await;
            let missing_sid = read_reply(&mut cr, 2).await;
            assert_eq!(missing_sid["error"]["code"], codes::INVALID_PARAMS, "{missing_sid}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 3).await["result"]["session_id"].as_str().unwrap().to_string();

            // Register controllable `stream` providers per session so side turns stay open deterministically.
            for (id, sid, pname) in [(4, &s1, "sidep1"), (5, &s2, "sidep2")] {
                rpc_send(
                    &mut cw,
                    json!({
                        "jsonrpc":"2.0","id":id,"method":"llm.register_provider",
                        "params":{"scope":"session","session_id":sid,"provider":pname,"default_model":"m","models":[{"model_id":"m"}],"callbacks":["stream"]}
                    }),
                )
                .await;
                assert!(read_reply(&mut cr, id).await.get("error").is_none());
                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":id + 10,"method":"llm.set_model","params":{"session_id":sid,"ref":format!("{pname}/m")}}),
                )
                .await;
                assert!(read_reply(&mut cr, id + 10).await.get("error").is_none());
            }

            // Seed one main turn in each session so `/side` can open on both S1 and S2.
            for (idx, sid) in [(20, &s1), (21, &s2)] {
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":idx,"method":"agent.prompt","params":{"session_id":sid,"input":"seed"}})).await;
                let seed_rep = read_reply(&mut cr, idx).await;
                assert!(seed_rep.get("error").is_none(), "{seed_rep}");
                let seed_tid = seed_rep["result"]["turn_id"].as_str().unwrap().to_string();
                let cb = loop {
                    let msg = rpc_read(&mut cr).await;
                    if msg["method"] == "callback.call" && msg["params"]["callback"] == "stream" {
                        break msg;
                    }
                };
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":cb["id"],"result":{"role":"assistant","content":[{"type":"text","text":"seeded"}]}})).await;
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":idx + 10,"method":"agent.wait","params":{"session_id":sid,"turn_id":seed_tid}})).await;
                let waited = read_reply(&mut cr, idx + 10).await;
                assert_eq!(waited["result"]["status"], "completed", "{waited}");

                let side_host = rpc.manager.session(sid).unwrap().host.clone();
                let side_info = call_service(&side_host, "conversations", "start", vec![]).await.unwrap();
                assert_eq!(side_info["selected"], true, "failed to open side on {sid}: {side_info}");
            }

            // On focused S1 side: `agent.continue` returns `agent.rejected`, stale `expected_epoch` returns `stale_session`,
            // and `request_id` enforces replay & conflict before routing into side.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":100,"method":"agent.continue","params":{"session_id":s1}})).await;
            let cont_err = read_reply(&mut cr, 100).await;
            assert_eq!(cont_err["error"]["data"]["code"], "agent.rejected", "{cont_err}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":101,"method":"agent.prompt","params":{"session_id":s1,"expected_epoch":"wrong-epoch","input":"stale"}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 101).await["error"]["data"]["code"], "stale_session");

            let mut cb_s1: Option<J> = None;
            async fn read_reply_keep_cb(
                cr: &mut (impl AsyncBufReadExt + Unpin),
                id: i64,
                sid: &str,
                cb: &mut Option<J>,
            ) -> J {
                loop {
                    let msg = rpc_read(cr).await;
                    if msg["id"] == id {
                        return msg;
                    }
                    if cb.is_none() && msg["method"] == "callback.call" && msg["params"]["session_id"] == sid {
                        *cb = Some(msg);
                    }
                }
            }

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":102,"method":"agent.prompt","params":{"session_id":s1,"request_id":"side-rid-1","input":"side-q1"}}),
            )
            .await;
            let sp1 = read_reply_keep_cb(&mut cr, 102, &s1, &mut cb_s1).await;
            assert!(sp1.get("error").is_none(), "{sp1}");
            let side_t1 = sp1["result"]["turn_id"].as_str().unwrap().to_string();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":103,"method":"agent.prompt","params":{"session_id":s1,"request_id":"side-rid-1","input":"side-q1"}}),
            )
            .await;
            let dup = read_reply_keep_cb(&mut cr, 103, &s1, &mut cb_s1).await;
            assert_eq!(dup["result"]["duplicate"], true, "{dup}");
            assert_eq!(dup["result"]["turn_id"], side_t1, "{dup}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":104,"method":"agent.prompt","params":{"session_id":s1,"request_id":"side-rid-1","input":"different"}}),
            )
            .await;
            assert_eq!(
                read_reply_keep_cb(&mut cr, 104, &s1, &mut cb_s1).await["error"]["data"]["code"],
                "request_id_conflict"
            );

            // Wait until S1 side turn 1 hits stream callback, then enqueue side turn 2 on S1.
            let cb_s1 = match cb_s1 {
                Some(msg) => msg,
                None => tokio::time::timeout(Duration::from_secs(4), async {
                    loop {
                        let msg = rpc_read(&mut cr).await;
                        if msg["method"] == "callback.call" && msg["params"]["session_id"] == s1 {
                            break msg;
                        }
                    }
                })
                .await
                .expect("waiting for cb_s1"),
            };
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":105,"method":"agent.prompt","params":{"session_id":s1,"input":"side-q2"}}),
            )
            .await;
            let sp2 = tokio::time::timeout(Duration::from_secs(4), read_reply(&mut cr, 105))
                .await
                .expect("waiting for sp2");
            assert_eq!(sp2["result"]["status"], "queued", "{sp2}");
            let side_t2 = sp2["result"]["turn_id"].as_str().unwrap().to_string();

            // S2 remains idle/isolated while S1 side has active turn + queued turn.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":106,"method":"agent.get","params":{"session_id":s1}})).await;
            let g1 = tokio::time::timeout(Duration::from_secs(4), read_reply(&mut cr, 106))
                .await
                .expect("waiting for g1");
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":107,"method":"agent.get","params":{"session_id":s2}})).await;
            let g2 = tokio::time::timeout(Duration::from_secs(4), read_reply(&mut cr, 107))
                .await
                .expect("waiting for g2");
            assert_eq!(g1["result"]["busy"], true, "{g1}");
            assert_eq!(g1["result"]["queued"], 1, "{g1}");
            assert_eq!(g2["result"]["busy"], false, "{g2}");

            // Park S1 side (`not active()`), then cancel queued `side_t2` and running `side_t1` by `turn_id`!
            let rt1_side = rpc.manager.session(&s1).unwrap();
            let toggled = call_service(&rt1_side.host, "conversations", "toggle", vec![])
                .await
                .unwrap();
            assert_eq!(toggled["selected"], false, "{toggled}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":109,"method":"agent.cancel","params":{"session_id":s1,"turn_id":side_t2}}),
            )
            .await;
            let can2 = tokio::time::timeout(Duration::from_secs(4), read_reply(&mut cr, 109))
                .await
                .expect("waiting for can2");
            assert_eq!(can2["result"]["turn_id"], side_t2, "{can2}");
            assert_eq!(can2["result"]["removed"].as_array().unwrap().len(), 1, "{can2}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":110,"method":"agent.cancel","params":{"session_id":s1,"turn_id":side_t1}}),
            )
            .await;
            let (mut can1, mut saw_cancel_req) = (None, false);
            tokio::time::timeout(Duration::from_secs(4), async {
                while can1.is_none() || !saw_cancel_req {
                    let msg = rpc_read(&mut cr).await;
                    if msg["id"] == 110 {
                        can1 = Some(msg);
                    } else if msg["method"] == "$/cancelRequest" && msg["params"]["id"] == cb_s1["id"] {
                        saw_cancel_req = true;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("waiting for can1 ({}) / cancel_req ({saw_cancel_req})", can1.is_some()));
            let can1 = can1.unwrap();
            assert_eq!(can1["result"]["turn_id"], side_t1, "{can1}");
            assert!(saw_cancel_req);

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":111,"method":"agent.wait","params":{"session_id":s1,"turn_id":side_t1}})).await;
            let wait1 = tokio::time::timeout(Duration::from_secs(4), read_reply(&mut cr, 111))
                .await
                .expect("waiting for wait1");
            assert_eq!(wait1["result"]["status"], "cancelled", "{wait1}");

            // S2's side conversation still works independently.
            let mut cb_s2: Option<J> = None;
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":112,"method":"agent.prompt","params":{"session_id":s2,"input":"s2-side"}})).await;
            let s2_turn = tokio::time::timeout(Duration::from_secs(4), read_reply_keep_cb(&mut cr, 112, &s2, &mut cb_s2))
                .await
                .expect("waiting for s2_turn")["result"]["turn_id"]
                .as_str()
                .unwrap()
                .to_string();
            let cb_s2 = match cb_s2 {
                Some(msg) => msg,
                None => tokio::time::timeout(Duration::from_secs(4), async {
                    loop {
                        let msg = rpc_read(&mut cr).await;
                        if msg["method"] == "callback.call" && msg["params"]["session_id"] == s2 {
                            break msg;
                        }
                    }
                })
                .await
                .expect("waiting for cb_s2"),
            };
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":cb_s2["id"],"result":{"role":"assistant","content":[{"type":"text","text":"s2-side-ok"}]}})).await;
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":113,"method":"agent.wait","params":{"session_id":s2,"turn_id":s2_turn}})).await;
            let wait2 = tokio::time::timeout(Duration::from_secs(4), read_reply(&mut cr, 113))
                .await
                .expect("waiting for wait2");
            assert_eq!(wait2["result"]["status"], "completed", "{wait2}");
            assert_eq!(wait2["result"]["text"], "s2-side-ok", "{wait2}");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tdd_peer_session_single_host_five_restrictions() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let dir1 = tempfile::tempdir().unwrap();
            let dir2 = tempfile::tempdir().unwrap();

            // Create and persist a session in another project (`dir2`) while primary owns `dir2`.
            let opts2 = mare_host::HostOptions {
                cwd: dir2.path().to_owned(),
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
            let h2 = mare_host::Host::new(opts2).await.unwrap();
            let (oc, os) = tokio::io::duplex(65536);
            let (osr, osw) = tokio::io::split(os);
            let t2 = tokio::task::spawn_local(super::serve::serve(h2.clone(), osr, osw, true, std::future::pending()));
            let (ocr, mut ocw) = tokio::io::split(oc);
            let mut ocr = BufReader::new(ocr);
            rpc_send(&mut ocw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{}}})).await;
            let init2 = read_reply(&mut ocr, 1).await;
            assert!(init2.get("error").is_none(), "{init2}");
            let s_other_id = init2["result"]["session_id"].as_str().unwrap().to_string();
            rpc_send(&mut ocw, json!({"jsonrpc":"2.0","id":2,"method":"session.get","params":{"session_id":s_other_id}})).await;
            let s_other_snap = read_reply(&mut ocr, 2).await;
            assert!(s_other_snap.get("error").is_none(), "h2 session.get failed: {s_other_snap}");
            let s_other_path = s_other_snap["result"]["path"].as_str().unwrap().to_string();
            assert!(prompt_and_wait(&mut ocr, &mut ocw, 3, &s_other_id, json!("other project msg")).await.get("error").is_none());
            drop(ocw);
            drop(ocr);
            tokio::time::timeout(Duration::from_secs(5), t2).await.unwrap().unwrap();
            h2.shutdown().await;

            // Start single-host server in `dir1` with peer permissions excluding `llm.set_model`,
            // `llm.set_effort`, `session.update`, and `session.list` (tested first for list hiding).
            let allow_no_list_no_llm = json!([
                "session.create",
                "session.load",
                "session.get",
                "session.fork",
                "options.get",
                "agent.prompt",
                "agent.wait"
            ]);
            let opts1 = mare_host::HostOptions {
                cwd: dir1.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "peer": { "allow": allow_no_list_no_llm },
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({}),
                no_user_plugins: true,
            };
            let host = mare_host::Host::new(opts1).await.unwrap();
            let (c1, s1_io) = tokio::io::duplex(65536);
            let (s1r, s1w) = tokio::io::split(s1_io);
            let primary_task = tokio::task::spawn_local(super::serve::serve(host.clone(), s1r, s1w, true, std::future::pending()));
            let (cr1, mut cw1) = tokio::io::split(c1);
            let mut cr1 = BufReader::new(cr1);
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{}}})).await;
            let init1 = read_reply(&mut cr1, 1).await;
            assert!(init1.get("error").is_none(), "{init1}");
            let s_a = init1["result"]["session_id"].as_str().unwrap().to_string();

            // Persist three same-project sessions: `s_a` (archived), `s_b` (`dup`, `faux/echo2`), `s_c` (`dup`, `faux/echo`).
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":2,"method":"session.get","params":{"session_id":s_a}})).await;
            let s_a_snap = read_reply(&mut cr1, 2).await;
            assert!(s_a_snap.get("error").is_none(), "s_a session.get failed: {s_a_snap}");
            let s_a_path = s_a_snap["result"]["path"].as_str().unwrap().to_string();
            assert!(prompt_and_wait(&mut cr1, &mut cw1, 3, &s_a, json!("in dir1 a")).await.get("error").is_none());

            // Create s_b in dir1, switch model to faux/echo2, persist turn, then switch to s_c with faux/echo.
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":4,"method":"session.create","params":{"name":"dup"}})).await;
            let s_b_snap = read_reply(&mut cr1, 4).await;
            assert!(s_b_snap.get("error").is_none(), "s_b session.create failed: {s_b_snap}");
            let s_b = s_b_snap["result"]["session_id"].as_str().unwrap().to_string();
            let s_b_path = s_b_snap["result"]["path"].as_str().unwrap().to_string();
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":5,"method":"options.set","params":{"session_id":s_b,"values":{"model":"faux/echo2"}}})).await;
            assert!(read_reply(&mut cr1, 5).await.get("error").is_none());
            assert!(prompt_and_wait(&mut cr1, &mut cw1, 6, &s_b, json!("echo2 turn")).await.get("error").is_none());

            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":7,"method":"session.create","params":{"name":"dup"}})).await;
            let s_c = read_reply(&mut cr1, 7).await["result"]["session_id"].as_str().unwrap().to_string();
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":8,"method":"options.set","params":{"session_id":s_c,"values":{"model":"faux/echo"}}})).await;
            assert!(read_reply(&mut cr1, 8).await.get("error").is_none());
            assert!(prompt_and_wait(&mut cr1, &mut cw1, 9, &s_c, json!("echo1 turn")).await.get("error").is_none());

            // Archive `s_a` so ambiguous/archived selector masking without `session.list` is also testable.
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":14,"method":"session.archive","params":{"session_id":s_a}})).await;
            assert!(read_reply(&mut cr1, 14).await.get("error").is_none());

            // Connect restricted peer via single-host `serve_peer`.
            let (pc, ps) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(ps);
            let peer_task = tokio::task::spawn_local(super::serve::serve_peer(host.clone(), psr, psw, None));
            let (pcr, mut pcw) = tokio::io::split(pc);
            let mut pcr = BufReader::new(pcr);
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{}}})).await;
            assert!(read_reply(&mut pcr, 1).await.get("error").is_none());

            // Restriction 1 (`lifecycle.lua:484,512`): session.load by path or path-like selector refused,
            // ambiguous title hides candidate IDs when `session.list` is not granted, archived hides short id.
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":20,"method":"session.load","params":{"path":s_other_path}})).await;
            let load_by_path = read_reply(&mut pcr, 20).await;
            assert!(load_by_path.get("error").is_some(), "peer session.load by path must fail: {load_by_path}");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":21,"method":"session.load","params":{"path":s_b_path}})).await;
            let load_same_path = read_reply(&mut pcr, 21).await;
            assert!(load_same_path.get("error").is_some(), "peer session.load by same-project path must fail: {load_same_path}");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":22,"method":"session.load","params":{"session_id":s_other_path}})).await;
            let load_pathlike = read_reply(&mut pcr, 22).await;
            assert_eq!(load_pathlike["error"]["data"]["code"], "invalid_arguments", "{load_pathlike}");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":23,"method":"session.load","params":{"session_id":s_other_id}})).await;
            let load_other_id = read_reply(&mut pcr, 23).await;
            assert_eq!(load_other_id["error"]["data"]["code"], "invalid_arguments", "{load_other_id}");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":24,"method":"session.load","params":{"session_id":"dup"}})).await;
            let load_dup = read_reply(&mut pcr, 24).await;
            let dup_msg = load_dup["error"]["message"].as_str().unwrap_or("");
            assert!(dup_msg.contains("matches more than one session") && !dup_msg.contains(&s_b[..8]), "ambiguous selector without session.list must hide candidates: {load_dup}");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":25,"method":"session.load","params":{"session_id":&s_a[..18]}})).await;
            let load_arch = read_reply(&mut pcr, 25).await;
            let arch_msg = load_arch["error"]["message"].as_str().unwrap_or("");
            assert!(arch_msg.contains("that session is archived") && !arch_msg.contains(&s_a[..8]), "archived selector without session.list must hide short id: {load_arch}");

            // Restriction 2 (`lifecycle.lua:656`): session.create with outside cwd denied.
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":26,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}})).await;
            let create_other = read_reply(&mut pcr, 26).await;
            assert_eq!(create_other["error"]["data"]["code"], "denied", "single-host peer session.create out of project must deny: {create_other}");

            // Restriction 3 (`lifecycle.lua:53-70`): D.authorize_settings refuses `session.load` when
            // `llm.set_model` is not permitted, leaving active session & model unchanged. (`session.fork`
            // is `access = "primary"`, so RPC admission rejects it before `fork.lua:491`.)
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":27,"method":"session.load","params":{"session_id":s_b}})).await;
            let load_model_denied = read_reply(&mut pcr, 27).await;
            assert_eq!(load_model_denied["error"]["data"]["code"], "denied", "session.load switching model without llm.set_model must deny: {load_model_denied}");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":29,"method":"session.fork","params":{"session_id":s_b}})).await;
            let fork_primary_denied = read_reply(&mut pcr, 29).await;
            assert_eq!(fork_primary_denied["error"]["data"]["code"], "denied", "primary-only session.fork must deny peer at RPC entry: {fork_primary_denied}");

            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":30,"method":"session.get","params":{"session_id":s_c}})).await;
            let active_after = read_reply(&mut pcr, 30).await;
            assert_eq!(active_after["result"]["session_id"], s_c, "refused switches must keep active session unchanged: {active_after}");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":31,"method":"options.get","params":{"session_id":s_c,"keys":["model"]}})).await;
            assert_eq!(read_reply(&mut pcr, 31).await["result"]["model"], "faux/echo");

            // Restriction 4 (`queries.lua:195`): session.get refuses cross-project id, path, and active S.path.
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":32,"method":"session.get","params":{"session_id":s_other_id}})).await;
            assert_eq!(read_reply(&mut pcr, 32).await["error"]["data"]["code"], "unknown_session");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":33,"method":"session.get","params":{"session_id":s_other_path}})).await;
            assert_eq!(read_reply(&mut pcr, 33).await["error"]["data"]["code"], "unknown_session");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":34,"method":"session.get","params":{"session_id":s_a_path}})).await;
            assert_eq!(read_reply(&mut pcr, 34).await["error"]["data"]["code"], "unknown_session");
            // Same-project session.get works cleanly.
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":35,"method":"session.get","params":{"session_id":s_b}})).await;
            let get_same = read_reply(&mut pcr, 35).await;
            assert_eq!(get_same["result"]["session_id"], s_b, "{get_same}");

            // Restriction 5 (`queries.lua:329`): test `session.list` and granted `llm.set_model` on a fresh host in `dir1`.
            drop(pcw);
            drop(pcr);
            tokio::time::timeout(Duration::from_secs(5), peer_task).await.unwrap().unwrap();
            drop(cw1);
            drop(cr1);
            tokio::time::timeout(Duration::from_secs(5), primary_task).await.unwrap().unwrap();
            host.shutdown().await;

            let opts1b = mare_host::HostOptions {
                cwd: dir1.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "peer": { "allow": ["session.list", "session.load", "session.get", "llm.set_model", "llm.set_effort"] },
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({}),
                no_user_plugins: true,
            };
            let host2 = mare_host::Host::new(opts1b).await.unwrap();
            let (pc2, ps2) = tokio::io::duplex(65536);
            let (ps2r, ps2w) = tokio::io::split(ps2);
            let peer_task2 = tokio::task::spawn_local(super::serve::serve_peer(host2.clone(), ps2r, ps2w, None));
            let (pc2r, mut pc2w) = tokio::io::split(pc2);
            let mut pc2r = BufReader::new(pc2r);
            rpc_send(&mut pc2w, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{}}})).await;
            assert!(read_reply(&mut pc2r, 1).await.get("error").is_none());

            rpc_send(&mut pc2w, json!({"jsonrpc":"2.0","id":40,"method":"session.list","params":{"all":true}})).await;
            assert_eq!(read_reply(&mut pc2r, 40).await["error"]["data"]["code"], "denied");
            rpc_send(&mut pc2w, json!({"jsonrpc":"2.0","id":41,"method":"session.list","params":{"cwd":dir2.path().to_string_lossy()}})).await;
            assert_eq!(read_reply(&mut pc2r, 41).await["error"]["data"]["code"], "denied");
            rpc_send(&mut pc2w, json!({"jsonrpc":"2.0","id":42,"method":"session.list","params":{}})).await;
            let list_ok = read_reply(&mut pc2r, 42).await;
            let listed_ids: Vec<&str> = list_ok["result"]["data"].as_array().unwrap().iter().filter_map(|r| r["session_id"].as_str()).collect();
            assert!(!listed_ids.contains(&s_other_id.as_str()), "peer session.list must omit other project: {list_ok}");
            assert!(listed_ids.contains(&s_c.as_str()), "peer session.list must include current project: {list_ok}");

            // With llm.set_model + llm.set_effort granted, loading s_b (which switches model to faux/echo2) succeeds.
            rpc_send(&mut pc2w, json!({"jsonrpc":"2.0","id":43,"method":"session.load","params":{"session_id":s_b}})).await;
            let load_ok = read_reply(&mut pc2r, 43).await;
            assert!(load_ok.get("error").is_none(), "granted peer session.load failed: {load_ok}");
            assert_eq!(load_ok["result"]["session_id"], s_b);

            drop(pc2w);
            drop(pc2r);
            tokio::time::timeout(Duration::from_secs(5), peer_task2).await.unwrap().unwrap();
            host2.shutdown().await;
            drop(host_guard);
        })
        .await;
}

#[tokio::test]
async fn tdd_peer_session_multi_host_target_restrictions() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir1, _g, rpc, mut cr, mut cw, task, s1) = setup_manager_rpc_with(
                json!({
                    "model": "faux/echo",
                    "peer": {
                        "allow": [
                            "session.create",
                            "session.load",
                            "session.get",
                            "session.list",
                            "session.list_items",
                            "session.list_records",
                            "options.get"
                        ]
                    },
                    "plugins": { "permissions": { "enabled": false } }
                }),
                json!({}),
                true,
            )
            .await;
            let dir2 = tempfile::tempdir().unwrap();

            // Create same-project second Host session `s_same2` and cross-project Host session `s_other`.
            assert!(prompt_and_wait(&mut cr, &mut cw, 2, &s1, json!("s1 turn")).await.get("error").is_none());
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":3,"method":"session.create","params":{}})).await;
            let s_same2 = read_reply(&mut cr, 3).await["result"]["session_id"].as_str().unwrap().to_string();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}})).await;
            let s_other_snap = read_reply(&mut cr, 4).await;
            let s_other = s_other_snap["result"]["session_id"].as_str().unwrap().to_string();
            let s_other_path = s_other_snap["result"]["path"].as_str().unwrap().to_string();
            assert!(prompt_and_wait(&mut cr, &mut cw, 5, &s_other, json!("other turn")).await.get("error").is_none());

            // Connect restricted peer to manager RPC (anchor host in dir1).
            let (pc, ps) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(ps);
            let peer_task = tokio::task::spawn_local(super::serve::serve_peer_manager(rpc.clone(), psr, psw, None));
            let (pcr, mut pcw) = tokio::io::split(pc);
            let mut pcr = BufReader::new(pcr);
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{}}})).await;
            assert!(read_reply(&mut pcr, 1).await.get("error").is_none());

            // Cross-project live session on another Host (`s_other`) MUST be rejected with `unknown_session`
            // on every peer-grantable session method (`session.get`, `session.list_items`, `session.list_records`).
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":20,"method":"session.get","params":{"session_id":s_other}})).await;
            let get_live_other = read_reply(&mut pcr, 20).await;
            assert_eq!(get_live_other["error"]["data"]["code"], "unknown_session", "multi-host peer session.get must reject cross-project target Host: {get_live_other}");

            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":21,"method":"session.list_items","params":{"session_id":s_other}})).await;
            let items_other = read_reply(&mut pcr, 21).await;
            assert_eq!(items_other["error"]["data"]["code"], "unknown_session", "multi-host peer session.list_items on cross-project Host must return unknown_session: {items_other}");

            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":22,"method":"session.list_records","params":{"session_id":s_other,"kind":"notes"}})).await;
            let records_other = read_reply(&mut pcr, 22).await;
            assert_eq!(records_other["error"]["data"]["code"], "unknown_session", "multi-host peer session.list_records on cross-project Host must return unknown_session: {records_other}");

            // Same-project session on secondary Host (`s_same2`) IS reachable via session.get and session.list_items.
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":23,"method":"session.get","params":{"session_id":s_same2}})).await;
            let get_same2 = read_reply(&mut pcr, 23).await;
            assert_eq!(get_same2["result"]["session_id"], s_same2, "{get_same2}");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":29,"method":"session.list_items","params":{"session_id":s_same2}})).await;
            let items_same2 = read_reply(&mut pcr, 29).await;
            assert!(items_same2.get("error").is_none(), "same-project second Host session.list_items must succeed: {items_same2}");

            // Close `s_other` (disk-only) -> session.get, session.list_items, session.load by path still refused!
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":6,"method":"session.close","params":{"session_id":s_other}})).await;
            assert!(read_reply(&mut cr, 6).await.get("error").is_none());

            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":24,"method":"session.get","params":{"session_id":s_other}})).await;
            assert_eq!(read_reply(&mut pcr, 24).await["error"]["data"]["code"], "unknown_session");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":30,"method":"session.list_items","params":{"session_id":s_other}})).await;
            assert_eq!(read_reply(&mut pcr, 30).await["error"]["data"]["code"], "unknown_session");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":25,"method":"session.load","params":{"path":s_other_path}})).await;
            assert!(read_reply(&mut pcr, 25).await.get("error").is_some());
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":26,"method":"session.list","params":{"all":true}})).await;
            assert_eq!(read_reply(&mut pcr, 26).await["error"]["data"]["code"], "denied");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":27,"method":"session.list","params":{"cwd":dir2.path().to_string_lossy()}})).await;
            assert_eq!(read_reply(&mut pcr, 27).await["error"]["data"]["code"], "denied");
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":28,"method":"session.list","params":{}})).await;
            let list_rep = read_reply(&mut pcr, 28).await;
            let ids: Vec<&str> = list_rep["result"]["data"].as_array().unwrap().iter().filter_map(|r| r["session_id"].as_str()).collect();
            assert!(!ids.contains(&s_other.as_str()), "multi-host list must exclude other project: {list_rep}");
            assert!(ids.contains(&s1.as_str()), "multi-host list must include same project: {list_rep}");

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
async fn tdd_remote_owner_runtime_remote_admin_toggle_updates_permitted_for_caller() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join("config/plugins")).unwrap();
            std::fs::write(
                home.path().join("config/plugins/admin-probe.lua"),
                r#"return {
    name = "admin-probe",
    provide = { "admin-probe" },
    contracts = {
        ["admin-probe"] = {
            methods = {
                check_logout = {
                    doc = "Return whether llm.logout is permitted for caller",
                    expose = "both",
                    access = "peer_default",
                    scope = "session",
                    params = { type = "object", properties = {}, additionalProperties = false },
                    order = {},
                    result = { type = "object", properties = { allowed = { type = "boolean" } }, required = { "allowed" } },
                },
            },
        },
    },
    apply = function(ctx)
        local Probe = require("cordis").class("AdminProbe", mare.Service)
        function Probe:constructor(c)
            Probe.super.constructor(self, c, "admin-probe")
        end
        function Probe:check_logout()
            return { allowed = mare.contracts.permitted("llm", "logout", self.ctx) }
        end
        ctx:plugin(Probe)
    end,
}
"#,
            )
            .unwrap();

            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "webserver": { "remote_admin": true },
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({}),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            assert!(rt.host.kernel.problems().is_empty(), "host problems: {:?}", rt.host.kernel.problems());
            let s1 = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(s1.clone()), false);

            // Connect a non-admin remote owner (`Principal::Owner { remote_admin: false }`) while
            // `webserver.remote_admin` is `true`, so `conn.session_ctxs[s1]` caches `ctx_id`.
            let (rc, rs) = tokio::io::duplex(65536);
            let (rsr, rsw) = tokio::io::split(rs);
            let remote_task = tokio::task::spawn_local(super::serve_inner(
                rpc.clone(),
                rsr,
                rsw,
                super::Principal::Owner { remote_admin: false },
                false,
                None,
                std::future::pending(),
            ));
            let (rcr, mut rcw) = tokio::io::split(rc);
            let mut rcr = BufReader::new(rcr);
            rpc_send(&mut rcw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{}}})).await;
            assert!(read_reply(&mut rcr, 1).await.get("error").is_none());

            rpc_send(
                &mut rcw,
                json!({"jsonrpc":"2.0","id":2,"method":"admin-probe.check_logout","params":{"session_id":s1}}),
            )
            .await;
            let before = read_reply(&mut rcr, 2).await;
            assert_eq!(before["result"]["allowed"], true, "remote_admin=true should allow llm.logout: {before}");

            // Toggle `webserver.remote_admin` to `false` at runtime on `rt.host.kernel`.
            let mut updated_cfg = rt.host.kernel.config();
            updated_cfg["webserver"]["remote_admin"] = json!(false);
            rt.host.kernel.set_config(updated_cfg);

            // Same remote connection (reusing cached `ctx_id`) must see `permitted_for_caller` drop to `false` synchronously.
            rpc_send(
                &mut rcw,
                json!({"jsonrpc":"2.0","id":3,"method":"admin-probe.check_logout","params":{"session_id":s1}}),
            )
            .await;
            let after = read_reply(&mut rcr, 3).await;
            assert_eq!(
                after["result"]["allowed"], false,
                "disabling webserver.remote_admin must revoke cached remote owner ctx_id permissions: {after}"
            );

            drop(rcw);
            drop(rcr);
            tokio::time::timeout(Duration::from_secs(5), remote_task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
            drop(host_guard);
        })
        .await;
}

#[tokio::test]
async fn rpc_load_locked_session_cancelled_select_returns_cancelled_not_session_id_mismatch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let dir = tempfile::tempdir().unwrap();
            let faux_path = home.path().join("faux.json");
            std::fs::write(&faux_path, json!([{ "text": "owner idle" }]).to_string()).unwrap();
            let _faux_guard = EnvGuard::set("MARE_FAUX_SCRIPT", &faux_path);

            let owner_opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({}),
                no_user_plugins: true,
            };
            let owner_mgr = mare_host::HostManager::new();
            let owner_rt = owner_mgr.create_session(owner_opts.clone()).await.unwrap();
            let owner_sid = owner_rt.session_id.clone();
            // Run and persist a turn on `owner_rt` so the session is indexed on disk while holding the lock.
            let owner_started =
                call_service(&owner_rt.host, "agent", "prompt", vec![json!("create locked session")]).await.unwrap();
            let owner_turn_id = owner_started["turn_id"].as_str().unwrap().to_owned();
            let _ = call_service(&owner_rt.host, "agent", "wait", vec![json!(owner_turn_id)]).await.unwrap();

            let reader_mgr = mare_host::HostManager::new();
            let reader_rt = reader_mgr.create_session(owner_opts.clone()).await.unwrap();
            let reader_sid = reader_rt.session_id.clone();
            let reader_rpc = RpcRuntime::new(reader_mgr, owner_opts, reader_rt.host.clone(), Some(reader_sid), false);

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let task =
                tokio::task::spawn_local(serve_manager(reader_rpc.clone(), sr, sw, true, None, std::future::pending()));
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
                        "capabilities": { "ui": true, "callbacks": true }
                    }
                }),
            )
            .await;
            let init = read_reply(&mut cr, 1).await;
            assert!(init.get("error").is_none(), "{init}");

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session.load",
                    "params": { "session_id": owner_sid }
                }),
            )
            .await;

            let mut saw_view_readonly = false;
            let load_reply = loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "ui.select" {
                    let items = msg["params"]["items"].as_array().cloned().unwrap_or_default();
                    if items.iter().any(|i| i["label"] == "View read-only") {
                        saw_view_readonly = true;
                    }
                    rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": msg["id"], "result": { "index": null } })).await;
                } else if msg["id"] == 2 {
                    break msg;
                }
            };
            assert!(saw_view_readonly, "locked session.load must present View read-only ui.select");
            assert_eq!(
                load_reply["error"]["data"]["code"], "cancelled",
                "cancelling View read-only select must return cancelled, not invalid_arguments/mismatch: {load_reply}"
            );
            assert!(
                load_reply["error"]["message"].as_str().unwrap_or_default().contains("session switch cancelled"),
                "unexpected error message: {load_reply}"
            );
            assert!(reader_rpc.manager.session(&owner_sid).is_err(), "failed load must not stay registered");
            assert!(!reader_rpc.manager.is_loading(&owner_sid), "failed load must release loading reservation");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = reader_rpc.manager.shutdown_all().await;
            let _ = owner_mgr.shutdown_all().await;
            drop(host_guard);
        })
        .await;
}

#[tokio::test]
async fn approval_started_before_transition_is_not_sent_for_new_session() {
    tokio::task::LocalSet::new().run_until(async {
        let (_home, _hg, _dir, _guard, rpc, cr, cw, task, old_sid) = setup_manager_rpc().await;
        let rt = rpc.manager.session(&old_sid).unwrap();
        struct GateReset;
        impl Drop for GateReset {
            fn drop(&mut self) { super::forward_approvals::tests::clear_flush_gate(); }
        }
        let _reset = GateReset;
        let (entered, release) = super::forward_approvals::tests::arm_flush_gate();
        let host = rt.host.clone();
        let approval = tokio::task::spawn_local(async move {
            let arg = json_to_lua(host.lua(), &json!({"host":"example.com","port":443})).unwrap();
            host.kernel.policy("net/approval-host", MultiValue::from_vec(vec![arg])).await
        });
        tokio::time::timeout(Duration::from_secs(5), entered).await.unwrap().unwrap();
        let svc = rt.host.service_table("session").unwrap();
        rt.host.lua().globals().set("TRANSITION_SVC", svc).unwrap();
        rt.host.lua().load(r#"local i=TRANSITION_SVC:info(); return TRANSITION_SVC:transition({mode='new'}, {session_id=i.id, generation=i.generation})"#).call_async::<mlua::Table>(()).await.unwrap();
        assert!(rpc.manager.active_ids().iter().any(|sid| sid != &old_sid));
        let _ = release.send(());
        let result = tokio::time::timeout(Duration::from_secs(2), approval).await.expect("old-session approval must fail closed").unwrap().unwrap();
        assert_eq!(result.get::<String>("decision").unwrap(), "deny");
        drop((cw, cr));
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        let _ = rpc.manager.shutdown_all().await;
    }).await;
}

#[tokio::test]
async fn transition_new_rekeys_registrations_and_elicitation_pending() {
    tokio::task::LocalSet::new().run_until(async {
        let (_home, _hg, _dir, _guard, rpc, mut cr, mut cw, task, old_sid) = setup_manager_rpc().await;
        let rt = rpc.manager.session(&old_sid).unwrap();
        let conn = rpc.connections.borrow().values().find_map(Weak::upgrade).unwrap();
        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"message.register_type","params":{"scope":"session","session_id":old_sid,"type":"rekey_test"}})).await;
        let registered = read_reply(&mut cr, 2).await;
        let registration_id = registered["result"]["registration_id"].as_str().expect("registration succeeds").to_owned();
        let svc = rt.host.service_table("session").unwrap();
        rt.host.lua().globals().set("TRANSITION_SVC", svc).unwrap();
        rt.host.lua().load(r#"local i = TRANSITION_SVC:info(); return TRANSITION_SVC:transition({mode="new"}, {session_id=i.id, generation=i.generation})"#).call_async::<mlua::Table>(()).await.unwrap();
        let new_sid = rpc.manager.active_ids().into_iter().find(|sid| sid != &old_sid).unwrap();
        {
            let regs = conn.global_registrations.borrow();
            let rec = &regs.by_id[&registration_id];
            assert!(matches!(&rec.scope, ResolvedRegistrationScope::Session(s) if s == &new_sid));
            assert_eq!(rec.active_session_instances.iter().collect::<Vec<_>>(), vec![&new_sid]);
        }
        conn.global_registrations.borrow_mut().on_session_closed(&old_sid);
        assert!(conn.global_registrations.borrow().by_id.contains_key(&registration_id));
        let host = rt.host.clone();
        let elicit = tokio::task::spawn_local(async move { host.bail_json("mcp/elicit", json!({"server":"srv","params":{"message":"ask"}})).await });
        let request = loop {
            let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
            if m["method"] == "mcp.elicitation" { break m; }
        };
        let id = request["id"].as_str().unwrap();
        assert_eq!(conn.pending.borrow().get(id).unwrap().session_id.as_deref(), Some(new_sid.as_str()));
        let host = rt.host.clone();
        let approval = tokio::task::spawn_local(async move {
            let arg = json_to_lua(host.lua(), &json!({"host":"example.com","port":443})).unwrap();
            host.kernel.policy("net/approval-host", MultiValue::from_vec(vec![arg])).await
        });
        let request = loop {
            let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
            if m["method"] == "approval.request" { break m; }
        };
        let id = request["id"].as_str().unwrap();
        assert_eq!(conn.pending.borrow().get(id).unwrap().session_id.as_deref(), Some(new_sid.as_str()));
        rt.host.answerer.acquire(rt.host.lua(), mare_host::ConnId(999_999), Box::new(|_| {}));
        tokio::time::timeout(Duration::from_secs(2), elicit).await.expect("elicitation must end on takeover").unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(2), approval).await.expect("approval must end on takeover").unwrap().unwrap();
        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":3,"method":"registrations.release","params":{"registration_id":registration_id}})).await;
        assert!(read_reply(&mut cr, 3).await.get("error").is_none());
        let types = call_service(&rt.host, "message", "list_types", vec![]).await.unwrap();
        assert!(!types["data"].as_array().unwrap().iter().any(|v| v["type"] == "rekey_test"));
        drop((cw, cr));
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        let _ = rpc.manager.shutdown_all().await;
    }).await;
}

#[tokio::test]
async fn rpc_session_in_place_new_transition_updates_host_manager_so_original_reloads_from_disk() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (home, _home_guard, _dir, _guard, rpc, mut cr, mut cw, task, _s0) =
                setup_manager_rpc_mode(mare_plugin::Mode::Rpc).await;
            let faux_path = home.path().join("faux.json");
            std::fs::write(&faux_path, json!([{ "text": "orig turn" }]).to_string()).unwrap();
            let _faux_guard = EnvGuard::set("MARE_FAUX_SCRIPT", &faux_path);

            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": 2, "method": "session.create", "params": {} })).await;
            let created = read_reply(&mut cr, 2).await;
            assert!(created.get("error").is_none(), "{created}");
            let orig_id = created["result"]["session_id"].as_str().unwrap().to_string();
            let p_res = prompt_and_wait(&mut cr, &mut cw, 20, &orig_id, json!("persist orig")).await;
            assert!(p_res.get("error").is_none(), "{p_res}");

            let orig_rt = rpc.manager.session(&orig_id).unwrap();
            call_service(
                &orig_rt.host,
                "session",
                "record",
                vec![json!("ui/card"), json!({ "kind": "proposed_plan", "title": "Plan", "markdown": "# Orig Plan" })],
            )
            .await
            .unwrap();

            let recs_before = call_service(
                &orig_rt.host,
                "session",
                "list_records",
                vec![json!("ui/card")],
            )
            .await
            .unwrap();
            assert_eq!(recs_before["data"].as_array().map(|a| a.len()), Some(1), "{recs_before}");

            // Trigger an in-place session:transition({ mode = "new" }) on the same Host.
            let session_svc = orig_rt.host.service_table("session").unwrap();
            orig_rt.host.lua().globals().set("TRANSITION_SVC", session_svc).unwrap();
            let trans_res = orig_rt
                .host
                .lua()
                .load(
                    r#"
                    local info = TRANSITION_SVC:info()
                    return TRANSITION_SVC:transition({ mode = "new" }, { session_id = info.id, generation = info.generation })
                    "#,
                )
                .call_async::<mlua::Table>(())
                .await
                .unwrap();
            assert_eq!(trans_res.get::<String>("status").unwrap(), "applied");

            let new_info = rpc
                .manager
                .active_ids()
                .into_iter()
                .filter_map(|id| rpc.manager.session(&id).ok())
                .find(|rt| std::ptr::eq(Arc::as_ptr(&rt.host), Arc::as_ptr(&orig_rt.host)))
                .expect("transitioned host must stay registered in HostManager");
            assert_ne!(
                new_info.session_id, orig_id,
                "HostManager must rekey runtime from {orig_id} to the new transitioned session id"
            );
            assert!(
                rpc.manager.session(&orig_id).is_err(),
                "HostManager must not keep transitioned host indexed under old id {orig_id}"
            );

            // Loading orig_id over RPC must reload orig_id from disk and read its persisted ui/card.
            rpc_send(
                &mut cw,
                json!({ "jsonrpc": "2.0", "id": 3, "method": "session.load", "params": { "session_id": orig_id } }),
            )
            .await;
            let loaded = read_reply(&mut cr, 3).await;
            assert!(loaded.get("error").is_none(), "{loaded}");
            assert_eq!(loaded["result"]["session_id"], orig_id, "{loaded}");

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "session.list_records",
                    "params": { "session_id": orig_id, "kind": "ui/card" }
                }),
            )
            .await;
            let recs_after = read_reply(&mut cr, 4).await;
            assert!(recs_after.get("error").is_none(), "{recs_after}");
            let data = recs_after["result"]["data"].as_array().unwrap();
            assert_eq!(data.len(), 1, "reloaded {orig_id} must expose its persisted ui/card: {recs_after}");
            assert_eq!(data[0]["markdown"], "# Orig Plan", "{recs_after}");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_session_load_connects_ui_before_session_loaded_without_duplicate_notify() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let dir = tempfile::tempdir().unwrap();
            let probe_log = home.path().join("loaded-ui-states.txt");
            std::fs::create_dir_all(home.path().join("config/plugins")).unwrap();
            std::fs::write(
                home.path().join("config/plugins/replay_notify_probe.lua"),
                format!(
                    r#"return {{
    name = "replay-notify-probe",
    inject = {{ "session" }},
    apply = function(ctx)
        ctx:on("session/loaded", function()
            local connected = mare.ui.connected()
            local f = assert(io.open({log:?}, "a"))
            f:write(tostring(connected) .. "\n")
            f:close()
            if connected then
                mare.ui.notify("Replayed 1 hook audit entry(s)", "info")
            end
        end)
    end,
}}"#,
                    log = probe_log.to_string_lossy()
                ),
            )
            .unwrap();

            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({}),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let s0 = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(s0.clone()), false);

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
                        "capabilities": { "ui": true, "callbacks": true }
                    }
                }),
            )
            .await;
            let init = read_reply(&mut cr, 1).await;
            assert!(init.get("error").is_none(), "{init}");

            // Create and persist session s1, then close it so session.load reloads it via Host::new.
            let faux_path = home.path().join("faux.json");
            std::fs::write(&faux_path, json!([{ "text": "replay setup" }]).to_string()).unwrap();
            let _faux_guard = EnvGuard::set("MARE_FAUX_SCRIPT", &faux_path);
            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": 2, "method": "session.create", "params": {} })).await;
            let s1 = read_reply(&mut cr, 2).await["result"]["session_id"].as_str().unwrap().to_string();
            let p_res = prompt_and_wait(&mut cr, &mut cw, 20, &s1, json!("persist s1")).await;
            assert!(p_res.get("error").is_none(), "{p_res}");
            let s1_rt = rpc.manager.session(&s1).unwrap();
            call_service(&s1_rt.host, "session", "record", vec![json!("ui/probe"), json!({ "ok": true })])
                .await
                .unwrap();

            rpc_send(
                &mut cw,
                json!({ "jsonrpc": "2.0", "id": 3, "method": "session.close", "params": { "session_id": s1 } }),
            )
            .await;
            assert!(read_reply(&mut cr, 3).await.get("error").is_none());

            let _ = std::fs::remove_file(&probe_log);
            rpc_send(
                &mut cw,
                json!({ "jsonrpc": "2.0", "id": 4, "method": "session.load", "params": { "session_id": s1 } }),
            )
            .await;

            let mut notifies = Vec::new();
            let loaded = loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "ui.notify" {
                    notifies.push(msg["params"].clone());
                } else if msg["id"] == 4 {
                    break msg;
                }
            };
            assert!(loaded.get("error").is_none(), "{loaded}");
            let states = std::fs::read_to_string(&probe_log).unwrap_or_default();
            assert_eq!(states.trim(), "true", "mare.ui.connected() must be true during session/loaded: {states:?}");
            let replay_notifies: Vec<_> = notifies
                .iter()
                .filter(|n| n["text"].as_str().is_some_and(|t| t.contains("Replayed 1 hook audit")))
                .collect();
            assert_eq!(replay_notifies.len(), 1, "expected exactly 1 replay notify, got: {notifies:?}");
            assert_eq!(replay_notifies[0]["session_id"], s1, "{replay_notifies:?}");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
            drop(host_guard);
        })
        .await;
}

#[tokio::test]
async fn session_receipts_are_bounded_and_replayed_across_connections() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_home, _hg, _dir, _guard, rpc, cr, cw, task, sid) = setup_manager_rpc().await;
            let conn = rpc.connections.borrow().values().find_map(Weak::upgrade).unwrap();
            for i in 0..257 {
                super::super::services::store_session_op_receipt(
                    &conn,
                    "create",
                    Some(format!("request-{i}")),
                    json!({"n":i}),
                    &sid,
                    &json!({"saved":i}),
                );
            }
            assert_eq!(rpc.session_op_receipts.borrow().len(), 256);
            assert!(
                super::super::services::lookup_session_op_receipt(&conn, "create", Some("request-0"), &json!({"n":0}))
                    .unwrap()
                    .is_none()
            );
            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let task2 =
                tokio::task::spawn_local(serve_manager(rpc.clone(), sr, sw, true, None, std::future::pending()));
            tokio::task::yield_now().await;
            let conn2 = rpc.connections.borrow().values().filter_map(Weak::upgrade).find(|c| c.id != conn.id).unwrap();
            let receipt = super::super::services::lookup_session_op_receipt(
                &conn2,
                "create",
                Some("request-256"),
                &json!({"n":256}),
            )
            .unwrap()
            .unwrap();
            assert_eq!(receipt, (sid, json!({"saved":256})));
            assert!(
                super::super::services::lookup_session_op_receipt(
                    &conn2,
                    "create",
                    Some("request-256"),
                    &json!({"n":999})
                )
                .is_err()
            );
            drop(client);
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}
