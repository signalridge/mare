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

#[tokio::test]
async fn rpc_hook_argument_projection_rejects_non_json_and_denies_policy_fail_closed() {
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
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"hooks":true},"callbackTimeoutMs":100}}),
            )
            .await;
            loop {
                if rpc_read(&mut cr).await["id"] == 1 {
                    break;
                }
            }
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0",
                    "id":2,
                    "method":"hooks.subscribe",
                    "params":{"hooks":[
                        {"event":"tool/before","mode":"policy","priority":10000},
                        {"event":"tool/approval","mode":"policy","priority":10000},
                        {"event":"custom/observer","mode":"emit","priority":10000}
                    ]}
                }),
            )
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
            lua.globals().set("proj_test_ctx", ctx).unwrap();
            let token = mare_binding::task::Token(tokio_util::sync::CancellationToken::new());
            lua.globals().set("proj_test_token", token).unwrap();

            // 1. Policy hook with a nested function must fail-closed (`deny`) without calling hook.call.
            let vote_fn: Table = lua
                .load(r#"return proj_test_ctx:policy("tool/before", { name = "bash", cb = function() end }, {})"#)
                .eval_async()
                .await
                .unwrap();
            assert_eq!(vote_fn.get::<String>("decision").unwrap(), "deny");
            assert!(
                vote_fn.get::<String>("reason").unwrap().contains("argument conversion failed"),
                "{vote_fn:?}"
            );

            // 2. Policy hook with a nested userdata must fail-closed (`deny`) without calling hook.call.
            let vote_ud: Table = lua
                .load(r#"return proj_test_ctx:policy("tool/before", { name = "bash", tok = proj_test_token }, {})"#)
                .eval_async()
                .await
                .unwrap();
            assert_eq!(vote_ud.get::<String>("decision").unwrap(), "deny");
            assert!(
                vote_ud.get::<String>("reason").unwrap().contains("argument conversion failed"),
                "{vote_ud:?}"
            );

            // 3. `tool/approval` projects its 3 JSON args and omits the 4th `cancel` Token userdata.
            let approval_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(
                        r#"return proj_test_ctx:policy("tool/approval", { id = "c1", name = "bash" }, {}, { decision = "ask" }, proj_test_token)"#,
                    )
                    .eval_async::<Table>()
                    .await
                    .unwrap()
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "tool/approval");
                    assert_eq!(msg["params"]["args"].as_array().unwrap().len(), 3, "{msg}");
                    rpc_send(
                        &mut cw,
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":{"decision":"allow"}}}),
                    )
                    .await;
                    break;
                }
            }
            assert_eq!(approval_fut.await.unwrap().get::<String>("decision").unwrap(), "allow");

            // 4. `tool/approval` still fails closed if one of the 3 JSON args has a function/userdata.
            let bad_approval: Table = lua
                .load(
                    r#"return proj_test_ctx:policy("tool/approval", { id = "c1", bad = function() end }, {}, { decision = "ask" }, proj_test_token)"#,
                )
                .eval_async()
                .await
                .unwrap();
            assert_eq!(bad_approval.get::<String>("decision").unwrap(), "deny");

            // 5. Non-policy observer with non-JSON arg does not emit partial hook.call, then a clean emit succeeds.
            lua.load(r#"proj_test_ctx:emit("custom/observer", { bad = function() end })"#)
                .exec_async()
                .await
                .unwrap();
            lua.load(r#"proj_test_ctx:emit("custom/observer", { ok = true })"#)
                .exec_async()
                .await
                .unwrap();
            let msg = loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    break msg;
                }
            };
            assert_eq!(msg["params"]["event"], "custom/observer");
            assert_eq!(msg["params"]["args"], json!([{"ok": true}]), "{msg}");

            // 6. `net/approval` abstaining with `null` does not hardcode-deny in RPC; kernel.policy
            // still denies if nobody approves, and allows if a later listener explicitly approves.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0",
                    "id":3,
                    "method":"hooks.subscribe",
                    "params":{"hooks":[{"event":"net/approval","mode":"policy","priority":10000}]}
                }),
            )
            .await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 3 {
                    assert!(msg.get("error").is_none(), "{msg}");
                    break;
                }
            }
            let net_abstain = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return proj_test_ctx:policy_with("net/approval", { require_explicit_approval = true }, { host = "example.com", port = 443 })"#)
                        .eval_async::<Table>()
                        .await
                        .unwrap()
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "net/approval");
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":null}})).await;
                    break;
                }
            }
            let net_vote = net_abstain.await.unwrap();
            assert_eq!(net_vote.get::<String>("decision").unwrap(), "deny");
            assert_eq!(net_vote.get::<Option<bool>>("unavailable").unwrap(), Some(true));

            lua.load(r#"proj_test_ctx:on("net/approval", function() return "allow" end, { priority = 0 })"#)
                .exec_async()
                .await
                .unwrap();
            let net_allow = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return proj_test_ctx:policy_with("net/approval", { require_explicit_approval = true }, { host = "example.com", port = 443 })"#)
                        .eval_async::<Table>()
                        .await
                        .unwrap()
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "net/approval");
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":null}})).await;
                    break;
                }
            }
            assert_eq!(net_allow.await.unwrap().get::<String>("decision").unwrap(), "allow");

            drop(cw);
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_hook_fixes_cover_checked_dispatch_null_votes_extra_args_and_request_prepare() {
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
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"hooks":true},"callbackTimeoutMs":100}}),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 1 {}

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0",
                    "id":2,
                    "method":"hooks.subscribe",
                    "params":{"hooks":[
                        {"event":"tool/before","mode":"policy","priority":10000},
                        {"event":"tool/approval","mode":"policy","priority":10000},
                        {"event":"tool/rewrite","mode":"waterfall","priority":10000},
                        {"event":"request/prepare","mode":"emit","priority":10000},
                        {"event":"custom/observer","mode":"emit","priority":10000}
                    ]}
                }),
            )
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
            lua.globals().set("fix_test_ctx", ctx).unwrap();
            let token = mare_binding::task::Token(tokio_util::sync::CancellationToken::new());
            lua.globals().set("fix_test_token", token).unwrap();

            // 1a. Non-policy conversion failure aborts emit_checked (`request/prepare`) without calling hook.call.
            let err = lua
                .load(r#"return fix_test_ctx:emit_checked("request/prepare", { bad = function() end })"#)
                .exec_async()
                .await
                .unwrap_err();
            assert!(err.to_string().contains("argument conversion failed"), "{err}");

            // 1b. Non-policy conversion failure aborts rewrite (`tool/rewrite`) instead of returning original args.
            let (rw_val, rw_err): (Value, Option<String>) = lua
                .load(
                    r#"return fix_test_ctx:rewrite("tool/rewrite", { name = "bash", arguments = { bad = function() end } })"#,
                )
                .eval_async()
                .await
                .unwrap();
            assert!(matches!(rw_val, Value::Nil), "{rw_val:?}");
            assert!(rw_err.as_deref().unwrap_or("").contains("argument conversion failed"), "{rw_err:?}");

            // 1c. Ordinary `emit` records delivery error in kernel.problems() on conversion failure.
            let problems_before = host.kernel.problems().len();
            lua.load(r#"fix_test_ctx:emit("custom/observer", { bad = function() end })"#)
                .exec_async()
                .await
                .unwrap();
            let problems = host.kernel.problems();
            assert!(problems.len() > problems_before, "expected delivery error in problems: {problems:?}");
            assert!(
                problems.iter().any(|p| p.contains("custom/observer") && p.contains("argument conversion failed")),
                "{problems:?}"
            );

            // 4. `tool/approval` rejects extra arguments beyond 4th cancel token.
            let extra_approval: Table = lua
                .load(
                    r#"return fix_test_ctx:policy_with("tool/approval", { require_explicit_approval = true }, { id = "c1" }, {}, { decision = "ask" }, fix_test_token, { extra = "hidden" })"#,
                )
                .eval_async()
                .await
                .unwrap();
            assert_eq!(extra_approval.get::<String>("decision").unwrap(), "deny");
            assert!(
                extra_approval.get::<String>("reason").unwrap().contains("at most 4 arguments"),
                "{extra_approval:?}"
            );

            // 5a. `request/prepare` with marked empty array `mare.json.array()` sends `[]`, not `{}`.
            let prep_arr_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return fix_test_ctx:emit_checked("request/prepare", mare.json.array())"#)
                        .exec_async()
                        .await
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "request/prepare");
                    assert_eq!(msg["params"]["args"], json!([[]]), "{msg}");
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":null}})).await;
                    break;
                }
            }
            prep_arr_fut.await.unwrap().unwrap();

            // 5b. `request/prepare` with unsupported root metatable is rejected.
            let prep_mt_err = lua
                .load(r#"return fix_test_ctx:emit_checked("request/prepare", setmetatable({}, { __index = {} }))"#)
                .exec_async()
                .await
                .unwrap_err();
            assert!(prep_mt_err.to_string().contains("unsupported metatable"), "{prep_mt_err}");

            // 5c. `request/prepare` strips only `cancel` Task Token and forwards remaining fields strictly.
            let prep_tok_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(
                        r#"return fix_test_ctx:emit_checked("request/prepare", { model = "x", cancel = fix_test_token })"#,
                    )
                    .exec_async()
                    .await
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "request/prepare");
                    assert_eq!(msg["params"]["args"], json!([{"model": "x"}]), "{msg}");
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":null}})).await;
                    break;
                }
            }
            prep_tok_fut.await.unwrap().unwrap();

            // 6. Invalid RPC policy answer with `arguments: null` is NOT stripped and must be denied.
            let null_field_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return fix_test_ctx:policy("tool/before", { name = "bash" }, {})"#)
                        .eval_async::<Table>()
                        .await
                        .unwrap()
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "tool/before");
                    rpc_send(
                        &mut cw,
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":{"decision":"allow","arguments":null}}}),
                    )
                    .await;
                    break;
                }
            }
            let null_field_vote = null_field_fut.await.unwrap();
            assert_eq!(null_field_vote.get::<String>("decision").unwrap(), "deny");
            assert!(
                null_field_vote.get::<String>("reason").unwrap().contains("arguments"),
                "{null_field_vote:?}"
            );

            drop(cw);
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

/// Non-policy RPC callbacks (`emit_checked`, `tool/rewrite`, ordinary `emit`) must fail closed on
/// incompatible `policy` subscriptions and propagate transport/protocol errors instead of returning `nil`.
#[tokio::test]
async fn rpc_non_policy_hooks_fail_closed_on_policy_subscription_and_transport_errors() {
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
                json!({"jsonrpc":"2.0","id":1,"method":"initialize",
                    "params":{"capabilities":{"hooks":true},"callbackTimeoutMs":25}}),
            )
            .await;
            loop {
                if rpc_read(&mut cr).await["id"] == 1 {
                    break;
                }
            }

            // 1. Subscribing to non-policy events (`request/prepare`, `tool/rewrite`) in `policy` mode
            // must fail closed rather than returning a `deny` table that `emit_checked` ignores or
            // `tool/rewrite` treats as rewritten arguments.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"hooks.subscribe","params":{"hooks":[
                    {"event":"request/prepare","mode":"policy"},
                    {"event":"tool/rewrite","mode":"policy"}
                ]}}),
            )
            .await;
            let sub_policy_ids: Vec<String> = loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 2 {
                    assert!(msg.get("error").is_none(), "{msg}");
                    break serde_json::from_value(msg["result"]["ids"].clone()).unwrap();
                }
            };

            let lua = host.lua();
            let ctx = mare_kernel::root_ctx(&host.kernel).unwrap();
            lua.globals().set("np_test_ctx", ctx).unwrap();

            let prep_err = lua
                .load(r#"return np_test_ctx:emit_checked("request/prepare", { fn_arg = function() end })"#)
                .exec_async()
                .await
                .unwrap_err();
            assert!(prep_err.to_string().contains("non-policy dispatch"), "{prep_err}");

            let (rw_val, rw_err): (mlua::Value, Option<String>) = lua
                .load(r#"return np_test_ctx:rewrite("tool/rewrite", { name = "bash", arguments = { a = 1 } })"#)
                .eval_async()
                .await
                .unwrap();
            assert!(matches!(rw_val, mlua::Value::Nil), "rewrite must fail, not return a deny table");
            assert!(
                rw_err.as_deref().is_some_and(|e| e.contains("non-policy dispatch")),
                "expected non-policy dispatch error, got {rw_err:?}"
            );

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"hooks.unsubscribe","params":{"ids":sub_policy_ids}}),
            )
            .await;
            loop {
                if rpc_read(&mut cr).await["id"] == 3 {
                    break;
                }
            }

            // 2. Non-policy subscriptions (`emit`/`waterfall`) must propagate timeout, RPC error,
            // malformed reply, and disconnect for `emit_checked` & `tool/rewrite`, and report for `emit`.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"hooks.subscribe","params":{"hooks":[
                    {"event":"request/prepare","mode":"emit"},
                    {"event":"tool/rewrite","mode":"waterfall"},
                    {"event":"test/ordinary-err","mode":"emit"}
                ]}}),
            )
            .await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 4 {
                    assert!(msg.get("error").is_none(), "{msg}");
                    break;
                }
            }

            // 2a. Timeout (no reply)
            let prep_timeout_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return np_test_ctx:emit_checked("request/prepare", { model = "m" })"#)
                        .exec_async()
                        .await
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "request/prepare");
                    break;
                }
            }
            let prep_timeout = prep_timeout_fut.await.unwrap().unwrap_err();
            assert!(prep_timeout.to_string().contains("no answer"), "{prep_timeout}");

            // 2b. RPC error reply on `tool/rewrite`
            let rw_rpc_err_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return np_test_ctx:rewrite("tool/rewrite", { name = "bash", arguments = { a = 1 } })"#)
                        .eval_async::<(mlua::Value, Option<String>)>()
                        .await
                        .unwrap()
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "tool/rewrite");
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32000,"message":"boom"}}))
                        .await;
                    break;
                }
            }
            let (rw_v, rw_e) = rw_rpc_err_fut.await.unwrap();
            assert!(matches!(rw_v, mlua::Value::Nil));
            assert!(rw_e.as_deref().is_some_and(|e| e.contains("no answer")), "{rw_e:?}");

            // 2c. Malformed reply on `request/prepare`
            let prep_malformed_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return np_test_ctx:emit_checked("request/prepare", { model = "m" })"#)
                        .exec_async()
                        .await
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "request/prepare");
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":"malformed"})).await;
                    break;
                }
            }
            let prep_malformed_err = prep_malformed_fut.await.unwrap().unwrap_err();
            assert!(prep_malformed_err.to_string().contains("invalid answer"), "{prep_malformed_err}");

            // 2d. Ordinary `emit` records the error in kernel problems instead of silently succeeding.
            let emit_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return np_test_ctx:emit("test/ordinary-err", { x = 1 })"#).exec_async().await.unwrap()
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "test/ordinary-err");
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":"malformed"})).await;
                    break;
                }
            }
            emit_fut.await.unwrap();
            assert!(
                host.kernel.problems().iter().any(|p| p.contains("test/ordinary-err") && p.contains("invalid answer")),
                "expected ordinary emit error in kernel problems: {:?}",
                host.kernel.problems()
            );

            // 2e. Disconnect while `hook.call` is in flight propagates error to `emit_checked` and `tool/rewrite`.
            let prep_disc_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return np_test_ctx:emit_checked("request/prepare", { model = "m" })"#)
                        .exec_async()
                        .await
                }
            });
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["method"] == "hook.call" {
                    assert_eq!(msg["params"]["event"], "request/prepare");
                    break;
                }
            }
            drop(cw);
            drop(cr);
            let prep_disc = prep_disc_fut.await.unwrap().unwrap_err();
            assert!(prep_disc.to_string().contains("no answer"), "{prep_disc}");

            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}
