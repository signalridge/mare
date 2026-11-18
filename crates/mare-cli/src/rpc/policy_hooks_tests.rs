use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

/// Remote voters on decision points (A3: a remote participant in a decision is a voter,
/// `mode = "policy"`, of a point the policy service lists): without capabilities.hooks nothing
/// subscribes; a deny, `false`, a malformed or a missing answer is a deny; a withdrawn capability
/// turns an existing voter into a deny; a point the service does not list refuses a remote voter.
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
            let events = ["tool/before", "tool/approval", "net/approval", "permission/verdict", "request/ready"];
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
            // No capability: even non-policy hook subscriptions are rejected (LZ261).
            let hooks: Vec<_> = events.iter().map(|event| json!({"event":event,"mode":"policy"})).collect();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"hooks.subscribe","params":{"hooks":hooks.clone()}}),
            )
            .await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 2 {
                    assert!(
                        msg["error"]["message"].as_str().is_some_and(|m| m.contains("capabilities.hooks")),
                        "expected capabilities.hooks error: {msg}"
                    );
                    break;
                }
            }
            // Enable capabilities.hooks to subscribe, then test toggling enabled = [false, true, false].
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":20,"method":"initialize",
                    "params":{"capabilities":{"hooks":true},"callbackTimeoutMs":25}}),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 20 {}
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":21,"method":"hooks.subscribe","params":{"hooks":hooks}}))
                .await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 21 {
                    assert!(msg.get("error").is_none(), "{msg}");
                    break;
                }
            }
            let lua = host.lua();
            let ctx = host.kernel.host_ctx().unwrap();
            lua.globals().set("category_test_ctx", ctx).unwrap();
            lua.globals().set("category_test_path", dir.path().join("side-effect").to_str().unwrap()).unwrap();
            let run = lua
                .load(
                    r#"return function(event)
            local vote = category_test_ctx:get("policy"):decide(event, { {} })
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
                        for (reply, malformed) in [
                            (Some(json!({"value":{"decision":"deny"}})), false),
                            (Some(json!({"value":false})), false),
                            (Some(json!("malformed envelope")), true),
                            (Some(json!([])), true),
                            (Some(json!([1])), true),
                            (Some(json!(42)), true),
                            (Some(json!(true)), true),
                            (Some(json!(null)), true),
                            (None, false),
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
                            if malformed {
                                assert!(
                                    vote.get::<String>("reason").unwrap().contains("answered no { value } envelope"),
                                    "{event}: {vote:?}"
                                );
                            }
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
            // An object without a vote is an abstention, not a malformed envelope.
            let abstain = lua
                .load("return function() return category_test_ctx:get('policy'):decide('request/ready', { {} }) end")
                .eval::<Function>()
                .unwrap();
            for reply in [json!({"value": null}), json!({})] {
                let f = abstain.clone();
                let vote = tokio::task::spawn_local(async move { f.call_async::<Table>(()).await.unwrap() });
                loop {
                    let msg = rpc_read(&mut cr).await;
                    if msg["method"] == "hook.call" {
                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":reply})).await;
                        break;
                    }
                }
                assert_eq!(vote.await.unwrap().get::<String>("decision").unwrap(), "allow");
            }
            let f = run.clone();
            let approved =
                tokio::task::spawn_local(async move { f.call_async::<Table>("request/ready").await.unwrap() });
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
            // a point the policy service does not list has no remote voters (A3)
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":6,"method":"initialize","params":{"capabilities":{"hooks":true}}}),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 6 {}
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":7,"method":"hooks.subscribe",
                    "params":{"hooks":[{"event":"third-party/new-policy","mode":"policy"}]}}),
            )
            .await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 7 {
                    assert_eq!(msg["error"]["code"], json!(codes::INVALID_PARAMS), "{msg}");
                    break;
                }
            }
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
                get.call::<Value>((tools, name)).map(|v| !v.is_nil()).unwrap()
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

            // Atomic hooks.subscribe: the second hook is refused (A3: no remote bail) -> the first
            // must not be registered either.
            let before_count = host.kernel.listener_count("agent/queue");
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "hooks.subscribe",
                    "params": {
                        "hooks": [
                            {"event": "agent/queue", "mode": "emit"},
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
            assert_eq!(host.kernel.listener_count("agent/queue"), before_count);

            // Valid hooks.subscribe returns revocable IDs, and hooks.unsubscribe removes them.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": "hooks.subscribe",
                    "params": {
                        "hooks": [
                            {"event": "agent/queue", "mode": "emit"},
                            {"event": "status/changed", "mode": "emit"}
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
            let status_before = host.kernel.listener_count("status/changed") - 1;
            assert_eq!(host.kernel.listener_count("agent/queue"), before_count + 1);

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
            assert_eq!(host.kernel.listener_count("agent/queue"), before_count);
            assert_eq!(host.kernel.listener_count("status/changed"), status_before + 1);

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
                        {"event":"tool/approval","mode":"policy","priority":10000}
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
            let ctx = host.kernel.host_ctx().unwrap();
            lua.globals().set("proj_test_ctx", ctx).unwrap();
            let token = mare_binding::task::Token(tokio_util::sync::CancellationToken::new());
            lua.globals().set("proj_test_token", token).unwrap();

            // 1. Policy hook with a nested function must fail-closed (`deny`) without calling hook.call.
            let vote_fn: Table = lua
                .load(r#"return proj_test_ctx:get("policy"):decide("tool/before", { { name = "bash", cb = function() end }, {} })"#)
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
                .load(r#"return proj_test_ctx:get("policy"):decide("tool/before", { { name = "bash", tok = proj_test_token }, {} })"#)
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
                        r#"return proj_test_ctx:get("policy"):decide("tool/approval", { { id = "c1", name = "bash" }, {}, { decision = "ask" }, proj_test_token })"#,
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
                    r#"return proj_test_ctx:get("policy"):decide("tool/approval", { { id = "c1", bad = function() end }, {}, { decision = "ask" }, proj_test_token })"#,
                )
                .eval_async()
                .await
                .unwrap();
            assert_eq!(bad_approval.get::<String>("decision").unwrap(), "deny");

            // 5. `net/approval` abstaining with `null` does not hardcode-deny in RPC; kernel.policy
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
                    lua.load(r#"return proj_test_ctx:get("policy"):decide("net/approval", { { host = "example.com", port = 443 } }, { require_explicit_approval = true })"#)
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

            lua.load(r#"proj_test_ctx:get("policy"):voter("net/approval", function() return "allow" end)"#)
                .exec_async()
                .await
                .unwrap();
            let net_allow = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return proj_test_ctx:get("policy"):decide("net/approval", { { host = "example.com", port = 443 } }, { require_explicit_approval = true })"#)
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
                        {"event":"request/prepare","mode":"serial","priority":10000}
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
            let ctx = host.kernel.host_ctx().unwrap();
            lua.globals().set("fix_test_ctx", ctx).unwrap();
            let token = mare_binding::task::Token(tokio_util::sync::CancellationToken::new());
            lua.globals().set("fix_test_token", token).unwrap();

            // 1a. Non-policy conversion failure aborts emit_checked (`request/prepare`) without calling hook.call.
            let err = lua
                .load(r#"return fix_test_ctx:get("bus"):emit_checked("request/prepare", { bad = function() end })"#)
                .exec_async()
                .await
                .unwrap_err();
            assert!(err.to_string().contains("argument conversion failed"), "{err}");

            // 1b. Non-policy conversion failure aborts rewrite (`tool/rewrite`) instead of returning original args.
            let (rw_val, rw_err): (Value, Option<String>) = lua
                .load(
                    r#"local r = fix_test_ctx:get("policy"):rewrite("tool/rewrite", { name = "bash", arguments = { bad = function() end } }); return r.arguments, r.reason"#,
                )
                .eval_async()
                .await
                .unwrap();
            assert!(matches!(rw_val, Value::Nil), "{rw_val:?}");
            assert!(rw_err.as_deref().unwrap_or("").contains("argument conversion failed"), "{rw_err:?}");

            // 4. `tool/approval` rejects extra arguments beyond 4th cancel token.
            let extra_approval: Table = lua
                .load(
                    r#"return fix_test_ctx:get("policy"):decide("tool/approval", { { id = "c1" }, {}, { decision = "ask" }, fix_test_token, { extra = "hidden" } }, { require_explicit_approval = true })"#,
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
                    lua.load(r#"return fix_test_ctx:get("bus"):emit_checked("request/prepare", mare.json.array())"#)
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
                .load(r#"return fix_test_ctx:get("bus"):emit_checked("request/prepare", setmetatable({}, { __index = {} }))"#)
                .exec_async()
                .await
                .unwrap_err();
            assert!(prep_mt_err.to_string().contains("unsupported metatable"), "{prep_mt_err}");

            // 5c. `request/prepare` strips only `cancel` Task Token and forwards remaining fields strictly.
            let prep_tok_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(
                        r#"return fix_test_ctx:get("bus"):emit_checked("request/prepare", { model = "x", cancel = fix_test_token })"#,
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
                    lua.load(r#"return fix_test_ctx:get("policy"):decide("tool/before", { { name = "bash" }, {} })"#)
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
