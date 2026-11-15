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

/// Revoking `capabilities.hooks` via re-initialize must fail closed for `emit_checked` and
/// `tool/rewrite`, deny `policy`, and leave ordinary observation (`emit`) non-intervening.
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
                        {"event":"request/prepare","mode":"emit","priority":10000},
                        {"event":"tool/rewrite","mode":"waterfall","priority":10000},
                        {"event":"custom/observer","mode":"emit","priority":10000},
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
            let ctx = mare_kernel::root_ctx(&host.kernel).unwrap();
            lua.globals().set("rev_ctx", ctx).unwrap();

            // 1. Checked dispatch (`request/prepare` via `emit_checked`) must fail closed.
            let prep_err = lua
                .load(r#"return rev_ctx:emit_checked("request/prepare", { model = "m" })"#)
                .exec_async()
                .await
                .unwrap_err();
            assert!(prep_err.to_string().contains("capabilities.hooks is required"), "{prep_err}");

            // 2. Rewrite dispatch (`tool/rewrite`) must fail closed rather than keeping original args.
            let (rw_val, rw_err): (Value, Option<String>) = lua
                .load(r#"return rev_ctx:rewrite("tool/rewrite", { name = "bash", arguments = { a = 1 } })"#)
                .eval_async()
                .await
                .unwrap();
            assert!(matches!(rw_val, Value::Nil), "{rw_val:?}");
            assert!(
                rw_err.as_deref().is_some_and(|e| e.contains("capabilities.hooks is required")),
                "expected capabilities.hooks error in rewrite: {rw_err:?}"
            );

            // 3. Policy dispatch (`tool/before`) must deny.
            let vote: mlua::Table = lua
                .load(r#"return rev_ctx:policy("tool/before", { name = "bash", arguments = {} })"#)
                .eval_async()
                .await
                .unwrap();
            assert_eq!(vote.get::<String>("decision").unwrap(), "deny");
            assert!(vote.get::<String>("reason").unwrap().contains("capabilities.hooks is required"));

            // 4. Ordinary observer (`emit`) remains non-intervening (no kernel problem reported).
            lua.load(r#"rev_ctx:emit("custom/observer", { ok = true })"#).exec_async().await.unwrap();
            assert!(
                !host.kernel.problems().iter().any(|p| p.contains("custom/observer")),
                "ordinary observer should not report error when hooks capability is withdrawn: {:?}",
                host.kernel.problems()
            );

            // 5. New non-policy subscriptions are also rejected while capabilities.hooks is false (LZ261).
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc":"2.0",
                    "id":4,
                    "method":"hooks.subscribe",
                    "params":{"hooks":[{"event":"request/prepare","mode":"emit"}]}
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
            let ctx = mare_kernel::root_ctx(&host.kernel).unwrap();
            let tools = host.service_table("tools").unwrap();
            lua.globals().set("rev_ctx", ctx).unwrap();
            lua.globals().set("rev_tools", tools).unwrap();

            let (is_error, error_code, content): (bool, String, String) = lua
                .load(
                    r#"
                    rev_tools:register(rev_ctx, "redact-probe", {
                        description = "probe",
                        parameters = { type = "object", properties = {} },
                        side_effect = "read",
                        idempotent = true,
                        execute = function() return { content = "SENSITIVE_SECRET" } end,
                    })
                    local r = rev_tools:execute(rev_ctx, { id = "tr-1", name = "redact-probe", arguments = {} }, {})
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

            let (tap_tx, mut tap_rx) = tokio::sync::mpsc::channel(256);
            host.kernel.add_tap(tap_tx);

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
            let ctx = mare_kernel::root_ctx(&host.kernel).unwrap();
            let llm = host.service_table("llm").unwrap();
            lua.globals().set("rb_ctx", ctx).unwrap();
            lua.globals().set("rb_llm", llm).unwrap();

            lua.load(
                r#"
                SEEN_SYSTEMS = {}
                rb_llm:register_provider(rb_ctx, {
                    name = "primary-probe",
                    is_configured = function() return true end,
                    models = { { id = "m", context_window = 100000, max_output = 4096 } },
                    stream = function(req)
                        SEEN_SYSTEMS[#SEEN_SYSTEMS + 1] = "primary:" .. tostring(req.system)
                        error({ message = "quota exhausted", kind = "quota", retryable = false })
                    end,
                })
                rb_llm:register_provider(rb_ctx, {
                    name = "fallback-probe",
                    is_configured = function() return true end,
                    models = { { id = "m", context_window = 100000, max_output = 4096 } },
                    stream = function(req)
                        SEEN_SYSTEMS[#SEEN_SYSTEMS + 1] = "fallback:" .. tostring(req.system)
                        return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "ok-from-fallback" } } }
                    end,
                })
                rb_llm:set_model(nil, "primary-probe/m", { save = false })
                "#,
            )
            .exec()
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
            while let Ok(ev) = tap_rx.try_recv() {
                if ev.name == "request/build" {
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

/// Primary and fallback models with functional parameter rules (`params.*.wire.*` and
/// `params.*.options[*].wire.*`) must succeed through RPC `request/build` hooks (restoring
/// original Lua `model` table identity) and event-stream taps without skipping hooks or
/// recording conversion failures.
#[tokio::test]
async fn rpc_request_build_hook_and_tap_preserve_model_functional_param_rules() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "primary-fn/m",
                    "fallback_models": ["fallback-fn/m"],
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session":true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let (tap_tx, mut tap_rx) = tokio::sync::mpsc::channel(256);
            host.kernel.add_tap(tap_tx);
            // The reliable tap is the RPC event-stream path: a conversion failure fails it closed.
            let (rel_tx, mut rel_rx) = tokio::sync::mpsc::channel(256);
            let rel_failure = host.kernel.add_reliable_tap(
                rel_tx,
                1 << 20,
                1 << 20,
                std::sync::Arc::new(|e| matches!(e, "request/prepare" | "request/build").then_some(true)),
            );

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
            let ctx = mare_kernel::root_ctx(&host.kernel).unwrap();
            let llm = host.service_table("llm").unwrap();
            lua.globals().set("rbf_ctx", ctx).unwrap();
            lua.globals().set("rbf_llm", llm).unwrap();

            lua.load(
                r#"
                SEEN_FN_SYSTEMS = {}
                rbf_llm:register_provider(rbf_ctx, {
                    name = "primary-fn",
                    is_configured = function() return true end,
                    models = { {
                        id = "m",
                        context_window = 100000,
                        max_output = 4096,
                        extra_array = mare.json.array(),
                        params = {
                            custom = {
                                default = true,
                                wire = { responses = function(req) req.test = true end },
                            },
                            mode = {
                                type = "enum",
                                default = "fast",
                                options = mare.json.array({
                                    { value = "fast", wire = { chat = function(req) req.fast = true end } },
                                    "deep",
                                }),
                            },
                            flag = {
                                type = "bool",
                                default = true,
                                wire = {
                                    responses = {
                                        [true] = function(req) req.flag = true end,
                                        [false] = function(req) req.flag = false end,
                                    },
                                },
                            },
                        },
                    } },
                    stream = function(req)
                        assert(type(req.model.params.custom.wire.responses) == "function")
                        assert(type(req.model.params.mode.options[1].wire.chat) == "function")
                        assert(type(req.model.params.flag.wire.responses[true]) == "function")
                        assert(mare.json.encode(req.model.extra_array) == "[]")
                        SEEN_FN_SYSTEMS[#SEEN_FN_SYSTEMS + 1] = "primary:" .. tostring(req.system)
                        error({ message = "quota exhausted", kind = "quota", retryable = false })
                    end,
                })
                rbf_llm:register_provider(rbf_ctx, {
                    name = "fallback-fn",
                    is_configured = function() return true end,
                    models = { {
                        id = "m",
                        context_window = 100000,
                        max_output = 4096,
                        params = {
                            fallback_rule = {
                                default = "on",
                                wire = { chat = function(req) req.fallback = true end },
                            },
                        },
                    } },
                    stream = function(req)
                        assert(type(req.model.params.fallback_rule.wire.chat) == "function")
                        SEEN_FN_SYSTEMS[#SEEN_FN_SYSTEMS + 1] = "fallback:" .. tostring(req.system)
                        return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "ok-with-fn-params" } } }
                    end,
                })
                rbf_llm:set_model(nil, "primary-fn/m", { save = false })
                "#,
            )
            .exec()
            .unwrap();

            let responder = tokio::task::spawn_local(async move {
                let mut seen_providers = Vec::new();
                while seen_providers.len() < 2 {
                    let msg = rpc_read(&mut cr).await;
                    if msg["method"] == "hook.call" && msg["params"]["event"] == "request/build" {
                        let mut req = msg["params"]["args"][0].clone();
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
            assert_eq!(result["text"], "ok-with-fn-params", "{result}");
            let systems: Vec<String> = lua.load("return SEEN_FN_SYSTEMS").eval().unwrap();
            assert!(
                host.kernel.problems().is_empty(),
                "unexpected kernel problems (systems={systems:?}): {:?}",
                host.kernel.problems()
            );
            assert_eq!(systems, vec!["primary:rpc-edited-primary-fn", "fallback:rpc-edited-fallback-fn"]);

            let (seen_providers, _cr, _cw) = responder.await.unwrap();
            assert_eq!(seen_providers, vec!["primary-fn", "fallback-fn"]);

            let mut tapped_providers = Vec::new();
            while let Ok(ev) = tap_rx.try_recv() {
                if ev.name == "request/build" {
                    tapped_providers.push(
                        ev.payload["model"]["provider"].as_str().unwrap_or("").to_string(),
                    );
                }
            }
            assert_eq!(tapped_providers, vec!["primary-fn", "fallback-fn"]);

            assert!(rel_failure.borrow().is_none(), "{:?}", *rel_failure.borrow());
            let mut reliable = Vec::new();
            while let Ok(ev) = rel_rx.try_recv() {
                let model = &ev.event.payload["model"];
                assert!(model["params"].is_object(), "{}: {}", ev.event.name, ev.event.payload);
                reliable.push(format!("{}:{}", ev.event.name, model["provider"].as_str().unwrap_or("")));
            }
            assert!(reliable.contains(&"request/prepare:primary-fn".to_string()), "{reliable:?}");
            assert!(reliable.contains(&"request/build:primary-fn".to_string()), "{reliable:?}");
            assert!(reliable.contains(&"request/build:fallback-fn".to_string()), "{reliable:?}");

            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        })
        .await;
}
