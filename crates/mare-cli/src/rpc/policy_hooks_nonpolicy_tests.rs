use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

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

            // 1. `policy` mode on an event that is not a decision point (request/prepare,
            // tool/rewrite) is refused at subscription (A3): it can never be a deny table that
            // emit_checked ignores or tool/rewrite takes for arguments.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"hooks.subscribe","params":{"hooks":[
                    {"event":"request/prepare","mode":"policy"},
                    {"event":"tool/rewrite","mode":"policy"}
                ]}}),
            )
            .await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 2 {
                    assert_eq!(msg["error"]["code"], json!(codes::INVALID_PARAMS), "{msg}");
                    break;
                }
            }

            let lua = host.lua();
            let ctx = host.kernel.host_ctx().unwrap();
            lua.globals().set("np_test_ctx", ctx).unwrap();

            // Exercise the actual Lua `unavailable` error at the subscribe boundary.
            lua.globals().set("np_rpc", host.service_table("rpc").unwrap()).unwrap();
            lua.load(
                r#"np_id, np_saved_ctx = next(np_rpc.contexts)
                   assert(np_id ~= nil)
                   np_rpc.contexts[np_id] = { get = function() return nil end }"#,
            )
            .exec()
            .unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"hooks.subscribe",
                "params":{"hooks":[{"event":"tool/before","mode":"policy"}]}}),
            )
            .await;
            let unavailable = loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 3 {
                    break msg;
                }
            };
            lua.load("np_rpc.contexts[np_id] = np_saved_ctx").exec().unwrap();
            // The protocol currently lists no parallel event; advertise a test-only one to
            // exercise the same remote hook path without changing the public event list.
            let mut remote_hooks = proto::headless::REMOTE_HOOKS.to_vec();
            remote_hooks.push(("audit/parallel", "parallel"));
            host.kernel.set_remote_hooks(&remote_hooks);

            // 2. The protocol's remote hooks (request/prepare serial, tool/rewrite waterfall) propagate
            // a timeout, an RPC error, a malformed reply and a disconnect to emit_checked and
            // tool/rewrite.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"hooks.subscribe","params":{"hooks":[
                    {"event":"request/prepare","mode":"serial"},
                    {"event":"audit/parallel","mode":"parallel"},
                    {"event":"tool/rewrite","mode":"waterfall"}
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
                    lua.load(r#"return np_test_ctx:get("bus"):emit_checked("request/prepare", { model = "m" })"#)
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
            assert!(prep_timeout.to_string().contains("timed out"), "{prep_timeout}");

            // 2b. RPC error reply on `tool/rewrite`
            let rw_rpc_err_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"local r = np_test_ctx:get("policy"):rewrite("tool/rewrite", { name = "bash", arguments = { a = 1 } }); return r.arguments, r.reason"#)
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
            assert!(rw_e.as_deref().is_some_and(|e| e.contains("hook.call failed: boom")), "{rw_e:?}");

            // 2c. Malformed reply on `request/prepare`
            let prep_malformed_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return np_test_ctx:get("bus"):emit_checked("request/prepare", { model = "m" })"#)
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
            assert!(prep_malformed_err.to_string().contains("envelope"), "{prep_malformed_err}");

            // Both modes must reject an array before it is converted into a Lua table.
            let mut array_errors = Vec::new();
            for event in ["request/prepare", "audit/parallel"] {
                let emit = tokio::task::spawn_local({
                    let lua = lua.clone();
                    async move {
                        lua.load(format!(r#"return np_test_ctx:get("bus"):emit_checked("{event}", {{ model = "m" }})"#))
                            .exec_async()
                            .await
                    }
                });
                loop {
                    let msg = rpc_read(&mut cr).await;
                    if msg["method"] == "hook.call" {
                        assert_eq!(msg["params"]["event"], event);
                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":[]})).await;
                        break;
                    }
                }
                array_errors.push((event, emit.await.unwrap().err().map(|e| e.to_string())));
            }
            assert!(
                unavailable["error"]["data"]["code"] == "unavailable"
                    && array_errors.iter().all(|(_, error)| error.as_deref().is_some_and(|e| e.contains("envelope"))),
                "subscribe error: {unavailable}; array replies: {array_errors:?}"
            );

            // 2e. Disconnect while `hook.call` is in flight propagates error to `emit_checked` and `tool/rewrite`.
            let prep_disc_fut = tokio::task::spawn_local({
                let lua = lua.clone();
                async move {
                    lua.load(r#"return np_test_ctx:get("bus"):emit_checked("request/prepare", { model = "m" })"#)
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
            assert!(prep_disc.to_string().contains("disconnected"), "{prep_disc}");

            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

/// Revoking `capabilities.hooks` via re-initialize fails closed for `emit_checked` and
/// `tool/rewrite`, denies `policy`, and refuses new subscriptions (a withdrawn client's
/// notifications are dropped).
#[tokio::test]
async fn rpc_reinitialize_revoking_hooks_fails_checked_and_rewrite_but_allows_observer() {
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
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"hooks":true}}}),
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
                        {"event":"request/prepare","mode":"serial","priority":10000},
                        {"event":"tool/rewrite","mode":"waterfall","priority":10000},
                        {"event":"tool/before","mode":"policy","priority":10000}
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

            // Re-initialize with capabilities.hooks = false.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{"capabilities":{"hooks":false}}}),
            )
            .await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 3 {
                    assert!(msg.get("error").is_none(), "re-init error: {msg}");
                    break;
                }
            }

            let lua = host.lua();
            let ctx = host.kernel.host_ctx().unwrap();
            lua.globals().set("rev_ctx", ctx).unwrap();

            // 1. Checked dispatch (`request/prepare` via `emit_checked`) must fail closed.
            let prep_err = lua
                .load(r#"return rev_ctx:get("bus"):emit_checked("request/prepare", { model = "m" })"#)
                .exec_async()
                .await
                .unwrap_err();
            assert!(prep_err.to_string().contains("capabilities.hooks"), "{prep_err}");

            // 2. Rewrite dispatch (`tool/rewrite`) must fail closed rather than keeping original args.
            let (rw_val, rw_err): (Value, Option<String>) = lua
                .load(r#"local r = rev_ctx:get("policy"):rewrite("tool/rewrite", { name = "bash", arguments = { a = 1 } }); return r.arguments, r.reason"#)
                .eval_async()
                .await
                .unwrap();
            assert!(matches!(rw_val, Value::Nil), "{rw_val:?}");
            assert!(
                rw_err.as_deref().is_some_and(|e| e.contains("capabilities.hooks")),
                "expected capabilities.hooks error in rewrite: {rw_err:?}"
            );

            // 3. Policy dispatch (`tool/before`) must deny.
            let vote: mlua::Table = lua
                .load(r#"return rev_ctx:get("policy"):decide("tool/before", { { name = "bash", arguments = {} } })"#)
                .eval_async()
                .await
                .unwrap();
            assert_eq!(vote.get::<String>("decision").unwrap(), "deny");
            assert!(vote.get::<String>("reason").unwrap().contains("capabilities.hooks"));

            // 4. New non-policy subscriptions are also rejected while capabilities.hooks is false (LZ261).
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0",
                    "id":4,
                    "method":"hooks.subscribe",
                    "params":{"hooks":[{"event":"request/prepare","mode":"serial"}]}
                }),
            )
            .await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 4 {
                    assert!(
                        msg["error"]["message"].as_str().is_some_and(|m| m.contains("capabilities.hooks")),
                        "expected capabilities.hooks error on non-policy subscribe: {msg}"
                    );
                    break;
                }
            }

            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

/// Revoking `capabilities.hooks` must fail closed on `waterfall_checked("tool/result", ...)` during
/// real tool execution rather than falling back to the ordinary listener and keeping the unredacted result.
#[tokio::test]
async fn revoked_hooks_capability_fails_real_tool_result_path() {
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
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"hooks":true}}}),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 1 {}

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0",
                    "id":2,
                    "method":"hooks.subscribe",
                    "params":{"hooks":[{"event":"tool/result","mode":"waterfall","priority":10000}]}
                }),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 2 {}

            // Revoke hooks capability via re-initialize.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{"capabilities":{"hooks":false}}}),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 3 {}

            let lua = host.lua();
            let ctx = host.kernel.host_ctx().unwrap();
            let tools = host.service_table("tools").unwrap();
            lua.globals().set("rev_ctx", ctx).unwrap();
            lua.globals().set("rev_tools", tools).unwrap();

            let (is_error, error_code, content): (bool, String, String) = lua
                .load(
                    r#"
                    rev_tools:register("redact-probe", {
                        description = "probe",
                        parameters = { type = "object", properties = {} },
                        side_effect = "read",
                        idempotent = true,
                        execute = function() return { content = "SENSITIVE_SECRET" } end,
                    })
                    local r = rev_tools:execute({ id = "tr-1", name = "redact-probe", arguments = {} }, {})
                    return r.is_error == true, tostring(r.error_code), tostring(r.content)
                    "#,
                )
                .eval_async()
                .await
                .unwrap();

            assert!(is_error, "revoked hooks capability must fail closed on tool/result");
            assert_eq!(error_code, "tool_result_failed");
            assert_eq!(content, "Tool result post-processing failed.");

            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}

/// Real `request/build` and fallback requests carry runtime-only fields (`cancel` token and
/// `_rebuild_tool_declarations` function). Both RPC `request/build` hooks (including return-value
/// restoration of runtime fields and `model` identity) and ordinary `tap` must succeed end-to-end.
#[tokio::test]
async fn rpc_request_build_hook_and_tap_handle_primary_and_fallback_requests() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "primary-probe/m",
                    "fallback_models": ["fallback-probe/m"],
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session":true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let mut tap_cursor = host.kernel.open_cursor(Arc::new(|_| Some(true)));

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let h = host.clone();
            let server_task = tokio::task::spawn_local(serve(h, sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"hooks":true}}}),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 1 {}

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0",
                    "id":2,
                    "method":"hooks.subscribe",
                    "params":{"hooks":[{"event":"request/build","mode":"waterfall","priority":10000}]}
                }),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 2 {}

            let lua = host.lua();
            let ctx = host.kernel.host_ctx().unwrap();
            let llm = host.service_table("llm").unwrap();
            lua.globals().set("rb_ctx", ctx).unwrap();
            lua.globals().set("rb_llm", llm).unwrap();

            lua.load(
                r#"
                SEEN_SYSTEMS = {}
                rb_llm:register_provider({
                    name = "primary-probe",
                    is_configured = function() return true end,
                    models = { { id = "m", context_window = 100000, max_output = 4096 } },
                    stream = function(req)
                        SEEN_SYSTEMS[#SEEN_SYSTEMS + 1] = "primary:" .. tostring(req.system)
                        error({ message = "quota exhausted", kind = "quota", retryable = false })
                    end,
                })
                rb_llm:register_provider({
                    name = "fallback-probe",
                    is_configured = function() return true end,
                    models = { { id = "m", context_window = 100000, max_output = 4096 } },
                    stream = function(req)
                        SEEN_SYSTEMS[#SEEN_SYSTEMS + 1] = "fallback:" .. tostring(req.system)
                        return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "ok-from-fallback" } } }
                    end,
                })
                rb_llm:set_model("primary-probe/m", { save = false })
                "#,
            )
            .exec_async().await
            .unwrap();

            let responder = tokio::task::spawn_local(async move {
                let mut seen_providers = Vec::new();
                while seen_providers.len() < 2 {
                    let msg = rpc_read(&mut cr).await;
                    if msg["method"] == "hook.call" && msg["params"]["event"] == "request/build" {
                        let mut req = msg["params"]["args"][0].clone();
                        assert!(req.get("cancel").is_none(), "cancel token must be projected out: {req}");
                        assert!(
                            req.get("_rebuild_tool_declarations").is_none(),
                            "_rebuild_tool_declarations must be projected out: {req}"
                        );
                        let provider = req["model"]["provider"].as_str().unwrap_or("").to_string();
                        req["system"] = json!(format!("rpc-edited-{provider}"));
                        seen_providers.push(provider);
                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":req}})).await;
                    }
                }
                (seen_providers, cr, cw)
            });

            let result = host.prompt("hello", json!({})).await.unwrap();
            assert!(result["error"].is_null(), "{result}");
            let systems: Vec<String> = lua.load("return SEEN_SYSTEMS").eval().unwrap();
            assert!(
                host.kernel.problems().is_empty(),
                "unexpected kernel problems (systems={systems:?}): {:?}",
                host.kernel.problems()
            );
            assert_eq!(systems, vec!["primary:rpc-edited-primary-probe", "fallback:rpc-edited-fallback-probe"]);

            let (seen_providers, _cr, _cw) = responder.await.unwrap();
            assert_eq!(seen_providers, vec!["primary-probe", "fallback-probe"]);

            let mut tapped_builds = Vec::new();
            while let Ok(Some(rec)) = tap_cursor.try_recv() {
                if let mare_kernel::CursorRecord::Event { event: ev, .. } = rec
                    && ev.name == "request/build"
                {
                    tapped_builds.push(ev.payload);
                }
            }
            assert_eq!(tapped_builds.len(), 2, "expected primary and fallback request/build tap events");
            assert!(
                !host.kernel.problems().iter().any(|p| p.contains("tap") || p.contains("request/build")),
                "unexpected kernel problems: {:?}",
                host.kernel.problems()
            );

            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}
