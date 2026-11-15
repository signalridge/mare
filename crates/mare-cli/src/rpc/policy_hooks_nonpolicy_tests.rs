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
