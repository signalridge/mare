//! Contract-derived exports: provide options, cached adapters, guards and result shaping.
use super::*;

#[test]
fn service_exports_reuses_compiled_invoke_across_methods_and_services() {
    let lua = Lua::new();
    let contracts_tbl: Table = lua
        .load(
            r#"{
                    svc_a = { methods = {
                        first = { doc = "first", expose = "both", params = { type = "object", additionalProperties = false }, result = { type = "boolean" } },
                        second = { doc = "second", expose = "both", params = { type = "object", additionalProperties = false }, result = { type = "boolean" } },
                    } },
                    svc_b = { methods = {
                        other = { doc = "other", expose = "both", params = { type = "object", additionalProperties = false }, result = { type = "boolean" } },
                    } },
                }"#,
        )
        .eval()
        .unwrap();
    let parsed = super::super::contracts::parse_contracts(&lua, Value::Table(contracts_tbl)).unwrap();
    let exp_a = ServiceExports::derive(&lua, "svc_a", &std::sync::Arc::new(parsed["svc_a"].clone())).unwrap().unwrap();
    let exp_b = ServiceExports::derive(&lua, "svc_b", &std::sync::Arc::new(parsed["svc_b"].clone())).unwrap().unwrap();
    assert!(exp_a.methods.borrow().is_empty(), "derive must not eagerly compile adapters");
    assert!(exp_a.guards.borrow().is_empty(), "derive must not eagerly construct guards");
    let first_a = exp_a.method(&lua, "first").unwrap().unwrap();
    let second_a = exp_a.method(&lua, "second").unwrap().unwrap();
    let other_b = exp_b.method(&lua, "other").unwrap().unwrap();
    let rawequal: Function = lua.globals().get("rawequal").unwrap();
    assert!(
        rawequal.call::<bool>((first_a.invoke.clone(), second_a.invoke.clone())).unwrap(),
        "methods within one service should share a single compiled invoke function"
    );
    assert!(
        rawequal.call::<bool>((first_a.invoke.clone(), other_b.invoke.clone())).unwrap(),
        "services in the same VM should share a single compiled invoke function"
    );
    // Guard lookup on a single method must materialize only that method's guard without
    // compiling adapters for untouched methods.
    assert!(exp_a.guards.borrow().is_empty());
    let g1 = exp_a.guard(&lua, "first").unwrap().unwrap();
    let g1_again = exp_a.guard(&lua, "first").unwrap().unwrap();
    assert!(rawequal.call::<bool>((g1, g1_again)).unwrap(), "guard lookup must cache per method");
    assert_eq!(exp_a.guards.borrow().len(), 1);
    assert!(exp_a.guard(&lua, "missing").unwrap().is_none());
}

#[tokio::test]
async fn host_method_registry_and_option_validation_cover_sync_async_and_errors() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();

            let bad_opt: Table = lua.load("return { bogus = true }").eval().unwrap();
            assert!(parse_options(lua, "demo", Some(bad_opt)).is_err());

            let essential_opt: Table = lua
                .load(
                    r#"return { contract = { essential = true, methods = { ping = { doc = "p", expose = "lua", result = { type = "boolean" } } } } }"#,
                )
                .eval()
                .unwrap();
            assert!(parse_options(lua, "demo", Some(essential_opt)).is_err());

            let owned = ServiceContract {
                required: vec![],
                optional: vec![],
                doc: None,
                methods: BTreeMap::new(),
                errors: BTreeMap::new(),
                essential: false,
                poisoned_allow: None,
                owner: Some("owner_plugin".into()),
                events: BTreeMap::new(),
                ..Default::default()
            };
            assert!(ServiceExports::derive(lua, "owned_demo", &std::sync::Arc::new(owned)).unwrap().is_none());

            let contracts_tbl: Table = lua
                .load(
                    r#"return {
                            demo_host = {
                                methods = {
                                    sync_op = {
                                        doc = "sync host op",
                                        expose = "both",
                                        provider = "host",
                                        params = { type = "object", properties = { v = { type = "integer" } }, required = { "v" }, additionalProperties = false },
                                        order = { "v" },
                                        result = { type = "object", properties = { kind = { type = "string" }, v = { type = "integer" } }, required = { "kind", "v" }, additionalProperties = false },
                                    },
                                    async_op = {
                                        doc = "async host op",
                                        expose = "both",
                                        provider = "host",
                                        params = { type = "object", properties = { v = { type = "integer" } }, required = { "v" }, additionalProperties = false },
                                        order = { "v" },
                                        result = { type = "object", properties = { kind = { type = "string" }, v = { type = "integer" } }, required = { "kind", "v" }, additionalProperties = false },
                                    },
                                },
                            },
                        }"#,
                )
                .eval()
                .unwrap();
            k.install_service_contracts(contracts_tbl).unwrap();
            let sync_fn = mare_shared::lua::reg::test_sync_fn(lua, |lua, v: i64| {
                    let t = lua.create_table()?;
                    t.set("kind", "sync")?;
                    t.set("v", v)?;
                    Ok(t)
                })
                .unwrap();
            let async_fn = mare_shared::lua::reg::test_async_fn(lua, |lua, v: i64| async move {
                    tokio::task::yield_now().await;
                    let t = lua.create_table()?;
                    t.set("kind", "async")?;
                    t.set("v", v)?;
                    Ok(t)
                })
                .unwrap();
            k.register_host_method("demo_host", "sync_op", sync_fn).unwrap();
            k.register_host_method_async("demo_host", "async_op", async_fn).unwrap();
            assert!(k.host_method_entry("demo_host", "sync_op").unwrap().is_some());
            assert!(k.host_method_entry("demo_host", "async_op").unwrap().is_some());
            assert!(k.host_method_entry("demo_host", "missing_op").unwrap().is_none());

            // Boot mounts host-only service contracts via mare.Service and prims.contracts.host_method.
            let mare = lua.create_table().unwrap();
            let task = lua.create_table().unwrap();
            task.set(
                "token",
                mare_shared::lua::reg::test_sync_fn(lua, |_, ()| {
                    Ok(mare_shared::lua::Token(CancellationToken::new()))
                })
                .unwrap(),
            )
            .unwrap();
            task.set("clock", mare_shared::lua::reg::test_sync_fn(lua, |_, ()| Ok(0.0_f64)).unwrap()).unwrap();
            mare.set("task", task).unwrap();
            mare.set("log", mare_shared::lua::reg::test_sync_fn(lua, |_, _: mlua::MultiValue| Ok(())).unwrap())
                .unwrap();
            lua.globals().set("mare", mare).unwrap();
            k.start().await.unwrap();
            let caller = k.open_owner("demo_caller", "user").unwrap();

            let sync_res = k
                .call_service_export(caller, None, "demo_host", "sync_op", json!({ "v": 1 }), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(sync_res["kind"], "sync");
            assert_eq!(sync_res["v"], 1);

            let async_res = k
                .call_service_export(caller, None, "demo_host", "async_op", json!({ "v": 2 }), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(async_res["kind"], "async");
            assert_eq!(async_res["v"], 2);

            let missing =
                k.call_service_export(caller, None, "demo_host", "missing_op", json!({}), CancellationToken::new()).await;
            assert!(missing.is_err());
            assert!(k.owner_registrations_matching(999, "demo.").is_empty());
            k.shutdown().await;
        })
        .await;
}

#[test]
fn lua_unchecked_registration_methods_still_enforce_disposer_normalization() {
    let lua = Lua::new();
    let contracts_tbl: Table = lua
        .load(
            r#"return {
                    reg_svc = {
                        methods = {
                            add = {
                                doc = "unchecked registration",
                                expose = "lua",
                                registration = true,
                                lua_unchecked = true,
                                params = { type = "object", additionalProperties = true },
                                order = { "..." },
                            },
                        },
                    },
                }"#,
        )
        .eval()
        .unwrap();
    let parsed = super::super::contracts::parse_contracts(&lua, Value::Table(contracts_tbl)).unwrap();
    let exports =
        ServiceExports::derive(&lua, "reg_svc", &std::sync::Arc::new(parsed["reg_svc"].clone())).unwrap().unwrap();
    let g = exports.guard(&lua, "add").unwrap().unwrap();
    assert!(!g.get::<bool>("passthrough").unwrap(), "registration methods must not bypass leave");
    assert!(g.get::<bool>("keep_extra").unwrap(), "unchecked registrations preserve extra return values");
    assert!(g.get::<Option<Function>>("enter").unwrap().is_none(), "lua_unchecked skips enter");
    let leave: Function = g.get("leave").unwrap();

    // 1. Non-disposer return (e.g. integer or bare nil) is rejected with invalid_result.
    let packed_bad: Table = lua.load("return table.pack(42)").eval().unwrap();
    let (val_bad, err_bad): (Value, Value) = leave.call(packed_bad).unwrap();
    assert!(val_bad.is_nil());
    assert!(err_bad.as_table().unwrap().get::<String>("code").unwrap() == "invalid_result");

    let packed_nil: Table = lua.load("return table.pack()").eval().unwrap();
    let (val_nil, err_nil): (Value, Value) = leave.call(packed_nil).unwrap();
    assert!(val_nil.is_nil());
    assert!(err_nil.as_table().unwrap().get::<String>("code").unwrap() == "invalid_result");

    // 2. Soft-fail `(nil, err)` is preserved without raising.
    let packed_soft_err: Table = lua.load("return table.pack(nil, 'bad entry')").eval().unwrap();
    let (val_soft, err_soft): (Value, Value) = leave.call(packed_soft_err).unwrap();
    assert!(val_soft.is_nil());
    assert!(err_soft.is_nil());

    // 2. Callable table disposer is normalized to a function and still invokes __call.
    let packed_tbl: Table = lua
        .load(
            r#"CALLED = 0
                local disp = setmetatable({}, { __call = function() CALLED = CALLED + 1 end })
                return table.pack(disp)"#,
        )
        .eval()
        .unwrap();
    let (val_ok, err_ok): (Value, Value) = leave.call(packed_tbl).unwrap();
    assert!(err_ok.is_nil());
    let disposer = val_ok.as_function().expect("callable table must be normalized to a function");
    disposer.call::<()>(()).unwrap();
    assert_eq!(lua.globals().get::<i64>("CALLED").unwrap(), 1);
}

#[tokio::test]
async fn export_calls_shape_empty_containers_using_cached_method_schemas() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = mlua::Lua::new();
            let k = Kernel::new(lua.clone(), json!({})).unwrap();
            let provider = k.open_owner("shape-prov", "user").unwrap();
            let options_tbl = lua.create_table().unwrap();
            let contract: Table = lua
                .load(
                    r#"return {
                            methods = {
                                echo = {
                                    doc = "shapes empty argument and result containers",
                                    expose = "both",
                                    params = {
                                        type = "object",
                                        properties = {
                                            tags = { type = "array", items = { type = "string" } },
                                        },
                                        required = { "tags" },
                                        additionalProperties = false,
                                    },
                                    order = { "tags" },
                                    result = {
                                        type = "object",
                                        properties = {
                                            items = { type = "array", items = { type = "string" } },
                                        },
                                        required = { "items" },
                                        additionalProperties = false,
                                    },
                                },
                            },
                        }"#,
                )
                .eval()
                .unwrap();
            options_tbl.set("contract", contract).unwrap();

            let impl_tbl = lua.create_table().unwrap();
            impl_tbl
                .set(
                    "echo",
                    mare_shared::lua::reg::test_sync_fn(&lua, |lua, (_self, tags): (Value, Table)| {
                        assert_eq!(tags.len()?, 0);
                        let out = lua.create_table()?;
                        // Plain empty Lua table `{}` should be shaped to `[]` against `result` schema.
                        out.set("items", lua.create_table()?)?;
                        Ok(out)
                    })
                    .unwrap(),
                )
                .unwrap();
            let val = Value::Table(impl_tbl);
            let admitted = k.admit_service(provider, "shape_svc", &val, Some(options_tbl), false).unwrap();
            let contract = std::sync::Arc::clone(&admitted.exports().as_ref().unwrap().contract);
            k.register_admitted(provider, "shape_svc", val, admitted).unwrap();

            let caller = k.open_owner("shape-caller", "user").unwrap();
            let res_json = k
                .call_service_export(caller, None, "shape_svc", "echo", json!({ "tags": [] }), CancellationToken::new())
                .await
                .expect("export call failed");
            assert_eq!(res_json, json!({ "items": [] }));

            // Exercise the Lua guard (`enter` + `leave`) using the cached method schemas.
            let exports = ServiceExports::derive(&lua, "shape_svc", &contract).unwrap().unwrap();
            let guard = exports.guard(&lua, "echo").unwrap().unwrap();
            let enter: Function = guard.get("enter").unwrap();
            let leave: Function = guard.get("leave").unwrap();
            let tags_tbl = lua.create_table().unwrap();
            let enter_err: Value = enter.call(Value::Table(tags_tbl.clone())).unwrap();
            assert!(enter_err.is_nil(), "guard enter failed: {enter_err:?}");
            assert_eq!(mare_shared::lua::lua_to_json(&lua, Value::Table(tags_tbl)).unwrap(), json!([]));
            let out_tbl = lua.create_table().unwrap();
            out_tbl.set("items", lua.create_table().unwrap()).unwrap();
            let packed = lua.create_table().unwrap();
            packed.set(1, out_tbl.clone()).unwrap();
            packed.set("n", 1).unwrap();
            let (_rep, leave_err): (Value, Value) = leave.call(packed).unwrap();
            assert!(leave_err.is_nil(), "guard leave failed: {leave_err:?}");
            assert_eq!(mare_shared::lua::lua_to_json(&lua, Value::Table(out_tbl)).unwrap(), json!({ "items": [] }));
        })
        .await;
}

#[tokio::test]
async fn nullable_service_method_returning_nil_validates_across_lua_and_json_rpc() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = Lua::new();
            let k = Kernel::new(lua.clone(), json!({})).unwrap();
            let provider = k.open_owner("nullable-prov", "user").unwrap();
            let options_tbl = lua.create_table().unwrap();
            let contract: Value = lua
                .load(
                    r#"return {
                            doc = "Nullable test service",
                            methods = {
                                lookup = {
                                    doc = "Returns string or nil",
                                    expose = "both",
                                    params = {
                                        type = "object",
                                        properties = { hit = { type = "boolean" } },
                                        required = { "hit" },
                                        additionalProperties = false,
                                    },
                                    order = { "hit" },
                                    result = { type = { "string", "null" } },
                                },
                            },
                        }"#,
                )
                .eval()
                .unwrap();
            options_tbl.set("contract", contract).unwrap();

            let impl_tbl = lua.create_table().unwrap();
            impl_tbl
                .set(
                    "lookup",
                    mare_shared::lua::reg::test_sync_fn(&lua, |_, (_self, hit): (Value, bool)| {
                        if hit { Ok(Some("found".to_string())) } else { Ok(None) }
                    })
                    .unwrap(),
                )
                .unwrap();
            let val = Value::Table(impl_tbl);
            let admitted = k.admit_service(provider, "nullable_svc", &val, Some(options_tbl), false).unwrap();
            let contract = std::sync::Arc::clone(&admitted.exports().as_ref().unwrap().contract);
            k.register_admitted(provider, "nullable_svc", val, admitted).unwrap();

            let caller = k.open_owner("nullable-caller", "user").unwrap();
            let miss = k
                .call_service_export(
                    caller,
                    None,
                    "nullable_svc",
                    "lookup",
                    json!({ "hit": false }),
                    CancellationToken::new(),
                )
                .await
                .expect("nullable method returning nil must succeed over JSON-RPC");
            assert_eq!(miss, json!(null));
            let hit = k
                .call_service_export(
                    caller,
                    None,
                    "nullable_svc",
                    "lookup",
                    json!({ "hit": true }),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert_eq!(hit, json!("found"));

            let exports = ServiceExports::derive(&lua, "nullable_svc", &contract).unwrap().unwrap();
            let guard = exports.guard(&lua, "lookup").unwrap().unwrap();
            let leave: Function = guard.get("leave").unwrap();
            let packed = lua.create_table().unwrap();
            packed.set("n", 0).unwrap();
            let (rep, leave_err): (Value, Value) = leave.call(packed).unwrap();
            assert!(leave_err.is_nil(), "guard leave failed: {leave_err:?}");
            assert!(rep.is_nil());
        })
        .await;
}
