use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

/// The producer declares policy through ctx:policy; names and subscription modes cannot downgrade it.
#[tokio::test]
async fn rpc_dispatch_category_enforces_all_policy_events() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({"model":"faux/echo","plugins":{"permissions":{"enabled":false}}}),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session":true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let h = host.clone();
            let server_task = tokio::task::spawn_local(serve(h, sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let events = [
                "tool/before",
                "tool/approval",
                "net/approval",
                "permission/verdict",
                "request/ready",
                "fs/edit-intent",
                "fs/write-intent",
                "third-party/new-policy",
            ];
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"capabilities":{"hooks":false},"callbackTimeoutMs":25}}),
            )
            .await;
            loop {
                if rpc_read(&mut cr).await["id"] == 1 {
                    break;
                }
            }
            // No capability: observer subscriptions stay legal. Classification happens at dispatch.
            let hooks: Vec<_> = events
                .iter()
                .enumerate()
                .map(|(i, event)| json!({"event":event,"mode":(["emit", "bail", "waterfall"][i % 3]),"priority":10000}))
                .collect();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"hooks.subscribe","params":{"hooks":hooks}}))
                .await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 2 {
                    assert!(msg.get("error").is_none(), "{msg}");
                    break;
                }
            }
            let lua = host.lua();
            let ctx = mare_kernel::root_ctx(&host.kernel).unwrap();
            lua.globals().set("category_test_ctx", ctx).unwrap();
            lua.globals().set("category_test_path", dir.path().join("side-effect").to_str().unwrap()).unwrap();
            let run = lua
                .load(
                    r#"return function(event)
            local vote = category_test_ctx:policy(event, {})
            if vote.decision == "allow" then
                local f = assert(io.open(category_test_path, "w")); f:write("executed"); f:close()
            end
            return vote
        end"#,
                )
                .eval::<Function>()
                .unwrap();
            for enabled in [false, true, false] {
                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":3,"method":"initialize",
                "params":{"capabilities":{"hooks":enabled},"callbackTimeoutMs":25}}),
                )
                .await;
                loop {
                    if rpc_read(&mut cr).await["id"] == 3 {
                        break;
                    }
                }
                for event in events {
                    if !enabled {
                        let vote = run.call_async::<Table>(event).await.unwrap();
                        assert_eq!(vote.get::<String>("decision").unwrap(), "deny", "{event}");
                        assert!(
                            vote.get::<String>("reason").unwrap().contains("capabilities.hooks"),
                            "{event}: {vote:?}"
                        );
                    } else {
                        for reply in [
                            Some(json!({"value":{"decision":"deny"}})),
                            Some(json!({"value":false})),
                            Some(json!("malformed envelope")),
                            None,
                        ] {
                            let f = run.clone();
                            let vote =
                                tokio::task::spawn_local(async move { f.call_async::<Table>(event).await.unwrap() });
                            loop {
                                let msg = rpc_read(&mut cr).await;
                                if msg["method"] == "hook.call" {
                                    assert_eq!(msg["params"]["event"], event);
                                    assert_eq!(msg["params"]["mode"], "policy");
                                    if let Some(reply) = reply {
                                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":reply})).await;
                                    }
                                    break;
                                }
                            }
                            let vote = vote.await.unwrap();
                            assert_eq!(vote.get::<String>("decision").unwrap(), "deny", "{event}: {vote:?}");
                        }
                    }
                    assert!(!dir.path().join("side-effect").exists(), "{event}: denied body executed");
                }
            }
            // Prove the guarded body is reachable when the host really authorizes it.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"initialize",
            "params":{"capabilities":{"hooks":true}}}),
            )
            .await;
            loop {
                if rpc_read(&mut cr).await["id"] == 4 {
                    break;
                }
            }
            let f = run.clone();
            let approved =
                tokio::task::spawn_local(async move { f.call_async::<Table>("third-party/new-policy").await.unwrap() });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    rpc_send(
                        &mut cw,
                        json!({"jsonrpc":"2.0","id":msg["id"],
                    "result":{"value":{"decision":"allow"}}}),
                    )
                    .await;
                    break;
                }
            }
            assert_eq!(approved.await.unwrap().get::<String>("decision").unwrap(), "allow");
            assert_eq!(std::fs::read_to_string(dir.path().join("side-effect")).unwrap(), "executed");
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"initialize",
            "params":{"capabilities":{"hooks":false}}}),
            )
            .await;
            loop {
                if rpc_read(&mut cr).await["id"] == 5 {
                    break;
                }
            }
            // Same unknown name, same listener: observation stays a no-op without capability.
            assert!(matches!(host.kernel.bail("third-party/new-policy", MultiValue::new()).await, Value::Nil));
            drop(cw);
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_tools_and_hooks_support_atomic_batches_and_revocation() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({"model":"faux/echo","plugins":{"permissions":{"enabled":false}}}),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session":true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let h = host.clone();
            let server_task = tokio::task::spawn_local(serve(h, sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"tools":true,"hooks":true}}}),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 1 {}

            // Atomic tools.register: second tool has unsupported schema -> first tool must be rolled back and return -32602.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools.register",
                    "params": {
                        "tools": [
                            {"name": "atomic_t1", "description": "t1", "parameters": {"type": "object"}},
                            {"name": "atomic_t2", "description": "t2", "parameters": {"type": "object", "properties": {"x": {"format": "email"}}}}
                        ]
                    }
                }),
            )
            .await;
            let msg = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 2 {
                    break m;
                }
            };
            let has_tool = |name: &str| -> bool {
                let tools = host.service_table("tools").unwrap();
                let get: Function = tools.get("get").unwrap();
                get.call::<Value>((tools, Value::Nil, name)).map(|v| !v.is_nil()).unwrap()
            };
            assert_eq!(msg["error"]["code"], codes::INVALID_PARAMS, "{msg}");
            assert!(!has_tool("atomic_t1"), "atomic_t1 must be rolled back when atomic_t2 fails");

            // Valid batch registration returns revocable IDs, and tools.unregister removes them idempotently.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools.register",
                    "params": {
                        "tools": [
                            {"name": "rev_t1", "description": "t1", "parameters": {"type": "object"}},
                            {"name": "rev_t2", "description": "t2", "parameters": {"type": "object"}}
                        ]
                    }
                }),
            )
            .await;
            let reg = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 3 {
                    break m;
                }
            };
            assert!(reg.get("error").is_none(), "{reg}");
            let tool_ids = reg["result"]["ids"].as_array().unwrap().clone();
            assert_eq!(tool_ids.len(), 2, "{reg}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc": "2.0", "id": 4, "method": "tools.unregister", "params": {"ids": [tool_ids[0].clone(), "nonexistent"]}}),
            )
            .await;
            let unreg = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 4 {
                    break m;
                }
            };
            assert_eq!(unreg["result"]["removed"], json!([tool_ids[0]]), "{unreg}");
            assert!(!has_tool("rev_t1"), "rev_t1 must be removed");
            assert!(has_tool("rev_t2"), "rev_t2 must remain registered");

            // Atomic hooks.subscribe: second hook is local -> first hook must not be registered.
            let before_count = host.kernel.listener_count("custom/atomic_hook");
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "hooks.subscribe",
                    "params": {
                        "hooks": [
                            {"event": "custom/atomic_hook", "mode": "emit"},
                            {"event": "provider/request", "mode": "bail"}
                        ]
                    }
                }),
            )
            .await;
            let h_err = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 5 {
                    break m;
                }
            };
            assert_eq!(h_err["error"]["code"], codes::INVALID_PARAMS, "{h_err}");
            assert_eq!(host.kernel.listener_count("custom/atomic_hook"), before_count);

            // Valid hooks.subscribe returns revocable IDs, and hooks.unsubscribe removes them.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": "hooks.subscribe",
                    "params": {
                        "hooks": [
                            {"event": "custom/rev_hook_1", "mode": "emit"},
                            {"event": "custom/rev_hook_2", "mode": "emit"}
                        ]
                    }
                }),
            )
            .await;
            let h_sub = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 6 {
                    break m;
                }
            };
            let hook_ids = h_sub["result"]["ids"].as_array().unwrap().clone();
            assert_eq!(hook_ids.len(), 2, "{h_sub}");
            assert_eq!(host.kernel.listener_count("custom/rev_hook_1"), 1);
            assert_eq!(host.kernel.listener_count("custom/rev_hook_2"), 1);

            rpc_send(
                &mut cw,
                json!({"jsonrpc": "2.0", "id": 7, "method": "hooks.unsubscribe", "params": {"ids": [hook_ids[0].clone(), "missing"]}}),
            )
            .await;
            let h_unsub = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 7 {
                    break m;
                }
            };
            assert_eq!(h_unsub["result"]["removed"], json!([hook_ids[0]]), "{h_unsub}");
            assert_eq!(host.kernel.listener_count("custom/rev_hook_1"), 0);
            assert_eq!(host.kernel.listener_count("custom/rev_hook_2"), 1);

            drop(cw);
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}
