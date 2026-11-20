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
                "capabilities": {
                    "tools": true,
                    "hooks": true,
                    "services": true,
                    "commands": true,
                    "callbacks": true,
                    "approvals": true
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
            let s2 = created["result"]["id"].as_str().unwrap().to_string();
            assert_ne!(s1, s2);

            // Relative `fs.read` routes to each session's workspace cwd.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"fs.read","params":{"session_id":s1,"path":"who.txt"}}),
            )
            .await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"fs.read","params":{"session_id":s2,"path":"who.txt"}}),
            )
            .await;
            let r1 = read_reply(&mut cr, 3).await;
            let r2 = read_reply(&mut cr, 4).await;
            assert_eq!(r1["result"]["dataBase64"], "b25l", "{r1}");
            assert_eq!(r2["result"]["dataBase64"], "dHdv", "{r2}");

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
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":70,"method":"prompt","params":{"session_id":s2,"text":"persist s2","wait":true}}),
            )
            .await;
            let p2 = read_reply(&mut cr, 70).await;
            assert!(p2.get("error").is_none(), "{p2}");

            // `session.close` unloads only `s2`; sibling `s1` and the process stay up.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":8,"method":"session.close","params":{"session_id":s2}}),
            )
            .await;
            let closed = read_reply(&mut cr, 8).await;
            assert_eq!(closed["result"]["ok"], true, "{closed}");
            assert_eq!(closed["result"]["session_id"], s2, "{closed}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":9,"method":"state.get","params":{"session_id":s1}}),
            )
            .await;
            assert!(read_reply(&mut cr, 9).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"state.get","params":{"session_id":s2}}),
            )
            .await;
            let dead = read_reply(&mut cr, 10).await;
            assert_eq!(dead["error"]["data"]["code"], "unknown_session", "{dead}");

            // `session.load` reloads persisted `s2` by session id back into HostManager.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":11,"method":"session.load","params":{"session":s2,"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let loaded = read_reply(&mut cr, 11).await;
            assert_eq!(loaded["result"]["id"], s2, "{loaded}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":12,"method":"state.get","params":{"session_id":s2}}),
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
                        "tools": [{ "name": "global_echo", "description": "global tool", "parameters": { "type": "object", "properties": {} } }]
                    }
                }),
            )
            .await;
            let r2 = read_reply(&mut cr, 2).await;
            assert!(r2.get("error").is_none(), "{r2}");

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools.register",
                    "params": {
                        "scope": "session",
                        "session_id": s1,
                        "tools": [{ "name": "only_s1", "description": "local tool", "parameters": { "type": "object", "properties": {} } }]
                    }
                }),
            )
            .await;
            let r3 = read_reply(&mut cr, 3).await;
            assert!(r3.get("error").is_none(), "{r3}");

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 31,
                    "method": "hooks.subscribe",
                    "params": { "scope": "all", "hooks": [{ "event": "tool/rewrite", "mode": "waterfall" }] }
                }),
            )
            .await;
            let h31 = read_reply(&mut cr, 31).await;
            assert!(h31.get("error").is_none(), "{h31}");

            // Create `s2` AFTER registering `Scope::All`; it must receive `global_echo` only.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"session.create","params":{"cwd":dir2.path().to_string_lossy()}}),
            )
            .await;
            let s2 = read_reply(&mut cr, 4).await["result"]["id"].as_str().unwrap().to_string();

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

            // Running a prompt in `s2` fires the global `tool/rewrite` hook and `global_echo` `tool.call`.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":90,"method":"prompt","params":{"session_id":s2,"text":"run global tool","wait":true}}),
            )
            .await;
            let expected_cwd = dir2.path().to_string_lossy().into_owned();
            let mut got_hook_call = false;
            let mut got_tool_call = false;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "tool/rewrite", "{msg}");
                    assert_eq!(msg["params"]["session_id"], s2, "{msg}");
                    let arg0 = msg["params"]["args"].get(0).cloned().unwrap_or(J::Null);
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":arg0}})).await;
                    got_hook_call = true;
                } else if msg["method"] == "approval.request" {
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"decision":"allow"}})).await;
                } else if msg["method"] == "tool.call" {
                    assert_eq!(msg["params"]["name"], "global_echo", "{msg}");
                    assert_eq!(msg["params"]["cwd"], expected_cwd, "{msg}");
                    rpc_send(
                        &mut cw,
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"ok"}],"isError":false}}),
                    )
                    .await;
                    got_tool_call = true;
                } else if msg["id"] == 90 {
                    assert!(msg.get("error").is_none(), "{msg}");
                    assert!(got_hook_call && got_tool_call, "prompt reply={msg}, hook={got_hook_call}, tool={got_tool_call}");
                    break;
                }
            }

            // Closing `s1` leaves `s2`'s global registration active.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"session.close","params":{"session_id":s1}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 5).await["result"]["ok"], true);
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
            let s2 = read_reply(&mut cr, 2).await["result"]["id"].as_str().unwrap().to_string();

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

            // `peer.message` with explicit `session_id` delivers to `s2` without waking `s1`.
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
                    "params": { "session_id": s2, "text": "hello session two" }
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
