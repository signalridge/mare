//! Service requirement checks for Lua and RPC callers, including peer access.
use super::*;

#[test]
fn check_service_requirement_tracks_live_services_methods_and_capabilities() {
    let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let lua = k.lua();
    let provider = k.open_owner("metrics_prov", "user").unwrap();

    // Missing service fails cleanly.
    assert_eq!(
        k.check_service_requirement("metrics", &["read".into()], &[]),
        Err("missing required service 'metrics'".to_string())
    );

    let mut rev_rx = k.subscribe_services_changed();
    let wake = std::sync::Arc::new(tokio::sync::Notify::new());
    k.add_service_wake(std::sync::Arc::downgrade(&wake));

    let opts_missing_cap: Table = lua
        .load(
            r#"return {
                    contract = {
                        capabilities = {
                            stream = { doc = "streaming", method = "subscribe_stream" },
                        },
                        methods = {
                            read = {
                                doc = "read metrics",
                                expose = "both",
                                params = { type = "object", properties = {}, additionalProperties = false },
                                order = {},
                                result = { type = "boolean" },
                            },
                            subscribe_stream = {
                                doc = "optional capability method",
                                optional = true,
                                expose = "both",
                                params = { type = "object", properties = {}, additionalProperties = false },
                                order = {},
                                result = { type = "boolean" },
                            },
                        },
                    },
                }"#,
        )
        .eval()
        .unwrap();
    let impl_tbl = lua.create_table().unwrap();
    impl_tbl.set("read", mare_shared::lua::reg::test_sync_fn(lua, |_, _: mlua::MultiValue| Ok(true)).unwrap()).unwrap();

    let val = Value::Table(impl_tbl);
    let admitted = k.admit_service(provider, "metrics", &val, Some(opts_missing_cap), false).unwrap();
    let seq = k.register_admitted(provider, "metrics", val, admitted).unwrap();
    assert!(rev_rx.has_changed().unwrap());
    let _ = rev_rx.borrow_and_update();

    // Service & method `read` exist, but optional capability `stream` is not implemented yet.
    assert!(k.check_service_requirement("metrics", &["read".into()], &[]).is_ok());
    assert_eq!(
        k.check_service_requirement("metrics", &["read".into()], &["stream".into()]),
        Err("service 'metrics' missing required capability 'stream'".to_string())
    );

    // Withdraw removes it and increments service revision.
    assert!(k.withdraw_now(provider, seq));
    assert!(rev_rx.has_changed().unwrap());
    assert!(k.check_service_requirement("metrics", &["read".into()], &[]).is_err());
}

#[test]
fn check_service_requirement_for_rpc_enforces_expose_both_and_peer_access() {
    let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let lua = k.lua();
    let provider = k.open_owner("rpc_svc_prov", "user").unwrap();
    let opts: Table = lua
        .load(
            r#"return {
                    contract = {
                        capabilities = {
                            lua_cap = { doc = "lua only cap", method = "local_only" },
                            primary_cap = { doc = "primary rpc cap", method = "primary_op" },
                            public_cap = { doc = "public rpc cap", method = "public_op" },
                        },
                        methods = {
                            local_only = {
                                doc = "lua only method",
                                expose = "lua",
                                params = { type = "object", properties = {}, additionalProperties = false },
                                order = {},
                                result = { type = "boolean" },
                            },
                            primary_op = {
                                doc = "primary rpc method",
                                expose = "both",
                                access = "primary",
                                params = { type = "object", properties = {}, additionalProperties = false },
                                order = {},
                                result = { type = "boolean" },
                            },
                            public_op = {
                                doc = "public rpc method with internal Lua-only capability",
                                expose = "both",
                                access = "peer_default",
                                requires_capabilities = { "lua_cap" },
                                params = { type = "object", properties = {}, additionalProperties = false },
                                order = {},
                                result = { type = "boolean" },
                            },
                            peer_guarded = {
                                doc = "peer-allowed method requiring explicit policy",
                                expose = "both",
                                access = "peer",
                                params = { type = "object", properties = {}, additionalProperties = false },
                                order = {},
                                result = { type = "boolean" },
                            },
                        },
                    },
                }"#,
        )
        .eval()
        .unwrap();
    let impl_tbl = lua.create_table().unwrap();
    for m in ["local_only", "primary_op", "public_op", "peer_guarded"] {
        impl_tbl.set(m, mare_shared::lua::reg::test_sync_fn(lua, |_, _: mlua::MultiValue| Ok(true)).unwrap()).unwrap();
    }
    let val = Value::Table(impl_tbl);
    let admitted = k.admit_service(provider, "svc", &val, Some(opts), false).unwrap();
    k.register_admitted(provider, "svc", val, admitted).unwrap();

    // Direct Lua requirement still sees all implemented methods, whereas explicit RPC `methods`
    // reject `expose = "lua"` and check caller authorization. Capabilities remain internal
    // implementation prerequisites (backing methods need not be RPC-exported).
    assert!(k.check_service_requirement("svc", &["local_only".into()], &[]).is_ok());
    assert_eq!(
        k.check_service_requirement_for_rpc("svc", &["local_only".into()], &[]),
        Err("service 'svc' method 'local_only' is not exported to RPC".to_string())
    );
    assert!(k.check_service_requirement_for_rpc("svc", &[], &["lua_cap".into()]).is_ok());
    assert!(k.check_service_requirement_for_rpc("svc", &[], &["primary_cap".into()]).is_ok());
    assert!(k.check_service_requirement_for_rpc("svc", &["primary_op".into()], &[]).is_ok());
    // `public_op` requires `lua_cap` internally; because `local_only` is implemented, readiness succeeds.
    assert!(k.check_service_requirement_for_rpc("svc", &["public_op".into()], &["public_cap".into()]).is_ok());

    // Restricted peer caller: `peer_default` passes, `peer` passes only when allowlisted, `primary` fails.
    let peer_caller = k.open_owner("peer_caller", "user").unwrap();
    k.set_caller_access(
        peer_caller,
        Some(CallerAccess {
            is_peer: true,
            allows: Rc::new(|svc, method, access| {
                access == "peer_default" || (svc == "svc" && method == "peer_guarded")
            }),
            allows_session_path: Rc::new(|| false),
        }),
    );
    assert!(
        k.check_service_requirement_for_rpc_caller(
            "svc",
            &["public_op".into(), "peer_guarded".into()],
            &["lua_cap".into()],
            Some(peer_caller),
        )
        .is_ok()
    );
    assert_eq!(
        k.check_service_requirement_for_rpc_caller("svc", &["primary_op".into()], &[], Some(peer_caller)),
        Err("service 'svc' method 'primary_op' is not allowed for peer caller".to_string())
    );
}

#[tokio::test]
async fn plain_cordis_provide_and_withdraw_notify_services_changed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let mare = k.lua().create_table().unwrap();
            let task = k.lua().create_table().unwrap();
            task.set(
                "token",
                mare_shared::lua::reg::test_sync_fn(k.lua(), |_, ()| {
                    Ok(mare_shared::lua::Token(tokio_util::sync::CancellationToken::new()))
                })
                .unwrap(),
            )
            .unwrap();
            task.set("clock", mare_shared::lua::reg::test_sync_fn(k.lua(), |_, ()| Ok(0.0_f64)).unwrap()).unwrap();
            mare.set("task", task).unwrap();
            mare.set("log", mare_shared::lua::reg::test_sync_fn(k.lua(), |_, _: mlua::MultiValue| Ok(())).unwrap())
                .unwrap();
            k.lua().globals().set("mare", mare).unwrap();
            let booted = k.cordis_boot().unwrap();
            let mut rev_rx = k.subscribe_services_changed();
            let _ = rev_rx.borrow_and_update();

            assert!(k.check_service_requirement_for_rpc("plain_cordis_svc", &[], &[]).is_err());

            let globals = k.lua().globals();
            globals.set("__test_booted", booted).unwrap();
            k.lua()
                .load(
                    r#"
                        local root = __test_booted.test_ctx().cordis
                        __test_fiber = root:plugin({
                            name = "plain-provider",
                            apply = function(ctx)
                                ctx:provide("plain_cordis_svc", { ok = true })
                            end,
                        })
                        "#,
                )
                .exec()
                .unwrap();
            for _ in 0..20 {
                tokio::task::yield_now().await;
                if rev_rx.has_changed().unwrap() {
                    break;
                }
            }

            assert!(rev_rx.has_changed().unwrap(), "providing a plain Cordis service must bump service_revision");
            let _ = rev_rx.borrow_and_update();
            assert!(k.check_service_requirement_for_rpc("plain_cordis_svc", &[], &[]).is_ok());

            k.lua().load("__test_fiber:dispose()").exec().unwrap();
            for _ in 0..20 {
                tokio::task::yield_now().await;
                if rev_rx.has_changed().unwrap() {
                    break;
                }
            }

            assert!(rev_rx.has_changed().unwrap(), "disposing a plain Cordis provider must bump service_revision");
            assert!(k.check_service_requirement_for_rpc("plain_cordis_svc", &[], &[]).is_err());
        })
        .await;
}
