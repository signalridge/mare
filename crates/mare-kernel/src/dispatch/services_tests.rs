//! Unit tests for `dispatch/services.rs`.

use std::cell::RefCell;
use std::rc::Rc;

use mlua::{Lua, Table, Value};
use tokio::sync::oneshot;

use super::Kernel;

const NAME: &str = "slot-test";
const OPTIONS: &str = r#"return { contract = { methods = {
        echo = { doc = "echo", expose = "both", params = { type = "object",
            properties = { text = { type = "string" } }, required = { "text" }, additionalProperties = false },
            order = { "text" }, result = { type = "string" } } } } }"#;

fn kernel() -> Kernel {
    Kernel::new(Lua::new(), serde_json::json!({})).unwrap()
}

#[tokio::test]
async fn changing_event_contracts_invalidates_the_bus_quiet_cache() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let kernel = kernel();
            kernel.lua().load("mare = mare or {}; mare.task = mare.task or { clock = function() return 0 end }; mare.log = mare.log or function() end").exec().unwrap();
            kernel.cordis_boot().unwrap();
            let quiet = kernel.bus("quiet").unwrap();
            let events = ["widget/activity-started", "widget/activity-completed"];
            for event in events {
                assert!(quiet.call::<bool>(event).unwrap(), "{event} initially has no tap");
            }
            let source = crate::PluginSource {
                name_hint: "widget-probe".into(),
                origin: crate::Origin::User,
                path: None,
                code: Some(br#"return { name = 'widget-probe', contracts = { widget = { methods = {}, events = {
                        ['activity-started'] = { doc = 'start', expose = 'both', delivery = 'lossy', ignorable = false,
                          retain = { key = 'item_id', cleared_by = 'widget/activity-completed' },
                          data = { type = 'object', properties = { item_id = { type = 'string' } }, required = { 'item_id' } },
                          example = { item_id = 'a' } },
                        ['activity-completed'] = { doc = 'end', expose = 'lua', delivery = 'lossy', ignorable = true,
                          data = { type = 'object', properties = { item_id = { type = 'string' } }, required = { 'item_id' } },
                          example = { item_id = 'a' } },
                    } } }, apply = function() end }"#),
            };
            let definition = kernel.load_def(&source).unwrap();
            assert!(kernel.merge_defs(vec![definition]).1.is_empty());
            for event in events {
                assert!(!quiet.call::<bool>(event).unwrap(), "{event} must be tapped after loading the contract");
            }
            assert!(kernel.set_defs(Vec::new()).is_empty());
            for event in events {
                assert!(quiet.call::<bool>(event).unwrap(), "{event} must be quiet after removing the contract");
            }
        })
        .await;
}

fn provide(kernel: &Kernel, owner: u64, marker: &str) -> mlua::Result<u64> {
    let value: Table = kernel.lua().load("return { echo = function(_, text) return text end }").eval()?;
    value.set("marker", marker)?;
    let value = Value::Table(value);
    let options: Table = kernel.lua().load(OPTIONS).eval()?;
    let admitted = kernel.admit_service(owner, NAME, &value, Some(options), false)?;
    kernel.register_admitted(owner, NAME, value, admitted)
}

fn marker(kernel: &Kernel) -> Option<String> {
    match kernel.service(NAME) {
        Some(Value::Table(value)) => Some(value.get("marker").unwrap()),
        _ => None,
    }
}

// Hold a real registration release inside dispose_ctx, after its services are cancelled but
// before the owner and its services are removed.
fn hold_disposal(kernel: &Kernel, owner: u64) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let entered = Rc::new(RefCell::new(Some(entered_tx)));
    let release = Rc::new(RefCell::new(Some(release_rx)));
    let disposer = mare_shared::lua::reg::test_async_fn(kernel.lua(), move |_, ()| {
        let entered = entered.borrow_mut().take().unwrap();
        let release = release.borrow_mut().take().unwrap();
        async move {
            entered.send(()).unwrap();
            release.await.unwrap();
            Ok(())
        }
    })
    .unwrap();
    kernel.st().ctxs.get_mut(&owner).unwrap().registrations.insert(
        "held".into(),
        Rc::new(RefCell::new(crate::dispatch::service_rpc::RegistrationSlot::new(Some(disposer)))),
    );
    (entered_rx, release_tx)
}

#[test]
fn a_second_live_provider_is_refused_and_the_first_stays() {
    let kernel = kernel();
    let first = kernel.open_owner("first", "user").unwrap();
    let second = kernel.open_owner("second", "user").unwrap();
    provide(&kernel, first, "first").unwrap();

    let error = provide(&kernel, second, "second").unwrap_err();
    assert!(error.to_string().contains("service `slot-test` is already provided"), "{error}");
    assert_eq!(crate::dispatch::service_error::ServiceCallError::from(error).code(), "already_provided");
    assert_eq!(marker(&kernel).as_deref(), Some("first"));
}

#[test]
fn a_closed_owners_leftover_provider_frees_the_name() {
    let kernel = kernel();
    let first = kernel.open_owner("first", "user").unwrap();
    let second = kernel.open_owner("second", "user").unwrap();
    provide(&kernel, first, "first").unwrap();
    // its fiber closed the owner without withdrawing the provider first
    kernel.owner_close(first);
    assert!(marker(&kernel).is_none());
    provide(&kernel, second, "second").unwrap();
    assert_eq!(marker(&kernel).as_deref(), Some("second"));
}

#[tokio::test]
async fn replacement_during_disposal_survives_the_old_owners_removal() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let kernel = kernel();
            let first = kernel.open_owner("first", "user").unwrap();
            let second = kernel.open_owner("second", "user").unwrap();
            let old_seq = provide(&kernel, first, "first").unwrap();
            let (entered, release) = hold_disposal(&kernel, first);
            let disposing = kernel.dispose_ctx(first);
            tokio::pin!(disposing);
            tokio::select! {
                _ = &mut disposing => panic!("disposal returned before its registration was released"),
                result = tokio::time::timeout(std::time::Duration::from_secs(5), entered) => {
                    result.expect("registration release did not start").unwrap()
                },
            }

            let new_seq = provide(&kernel, second, "second").unwrap();
            assert_eq!(marker(&kernel).as_deref(), Some("second"));
            assert!(!kernel.withdraw_now(first, new_seq));
            assert!(!kernel.withdraw_now(second, old_seq));
            release.send(()).unwrap();
            disposing.await;
            assert_eq!(marker(&kernel).as_deref(), Some("second"));
            assert!(!kernel.withdraw_now(first, old_seq));
            assert!(kernel.withdraw_now(second, new_seq));
            assert!(marker(&kernel).is_none());
        })
        .await;
}

#[tokio::test]
async fn readers_ignore_a_cancelled_provider_during_disposal() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let kernel = kernel();
            let owner = kernel.open_owner("first", "user").unwrap();
            let caller = kernel.open_owner("caller", "user").unwrap();
            kernel.set_caller_access(
                caller,
                Some(crate::CallerAccess {
                    is_peer: true,
                    allows: Rc::new(|_, _, _| false),
                    allows_session_path: Rc::new(|| false),
                }),
            );
            provide(&kernel, owner, "first").unwrap();
            assert!(kernel.declared_contract(NAME).is_some());
            assert!(kernel.has_service_exports());
            assert!(!kernel.service_exports().is_empty());
            assert!(kernel.service_method(NAME, "echo").is_some());
            assert!(!kernel.permitted_for_caller(Some(caller), NAME, "missing"));
            let (entered, release) = hold_disposal(&kernel, owner);
            let disposing = kernel.dispose_ctx(owner);
            tokio::pin!(disposing);
            tokio::select! {
                _ = &mut disposing => panic!("disposal returned before its registration was released"),
                result = tokio::time::timeout(std::time::Duration::from_secs(5), entered) => {
                    result.expect("registration release did not start").unwrap()
                },
            }

            assert!(kernel.service(NAME).is_none());
            assert!(kernel.declared_contract(NAME).is_none());
            assert!(!kernel.has_service_exports());
            assert!(kernel.service_exports().is_empty());
            assert!(kernel.service_method(NAME, "echo").is_none());
            assert!(kernel.permitted_for_caller(Some(caller), NAME, "missing"));
            assert!(kernel.validate_result(NAME, "echo", Value::Nil).unwrap_err().contains("unavailable"));
            let error = kernel
                .call_service_export(caller, None, NAME, "echo", serde_json::json!({}), Default::default())
                .await
                .unwrap_err();
            assert!(matches!(error, crate::ServiceCallError::Unavailable));
            release.send(()).unwrap();
            disposing.await;
        })
        .await;
}

#[test]
fn host_provider_methods_are_reserved_and_not_overridable_by_plugins() {
    let kernel = kernel();
    // Third-party plugin cannot declare provider = "host"
    let third_party = crate::PluginSource {
        name_hint: "third-host".into(),
        origin: crate::Origin::User,
        path: None,
        code: Some(
            br#"return {
                    name = "third-host",
                    contracts = {
                        custom = {
                            methods = {
                                ping = { doc = "host ping", expose = "lua", provider = "host", result = { type = "boolean" } },
                            },
                        },
                    },
                    apply = function() end,
                }"#,
        ),
    };
    let err = kernel.load_def(&third_party).err().expect("plugin contract with provider=host must fail");
    assert!(err.to_string().contains("host"), "{err}");

    // Runtime options.contract cannot declare provider = "host"
    let owner = kernel.open_owner("rt-probe", "user").unwrap();
    let runtime_opts: Table = kernel
        .lua()
        .load(
            r#"return { contract = { methods = {
                    ping = { doc = "host ping", expose = "lua", provider = "host", result = { type = "boolean" } },
                } } }"#,
        )
        .eval()
        .unwrap();
    let impl_val: Value = kernel.lua().load("return {}").eval().unwrap();
    let err = kernel
        .admit_service(owner, "rt-host", &impl_val, Some(runtime_opts), false)
        .err()
        .expect("runtime contract with provider=host must fail")
        .to_string();
    assert!(err.contains("host"), "{err}");

    // Built-in installed contract with mixed host + plugin methods:
    let builtin_contracts: Table = kernel
        .lua()
        .load(
            r#"return {
                    hybrid = {
                        methods = {
                            host_op = { doc = "host op", expose = "lua", provider = "host", result = { type = "boolean" } },
                            plugin_op = { doc = "plugin op", expose = "lua", result = { type = "boolean" } },
                        },
                    },
                }"#,
        )
        .eval()
        .unwrap();
    kernel.install_service_contracts(builtin_contracts).unwrap();

    // Implementing only plugin_op is admitted
    let ok_impl: Value = kernel.lua().load("return { plugin_op = function() return true end }").eval().unwrap();
    kernel.admit_service(owner, "hybrid", &ok_impl, None, false).expect("plugin omitting host_op must be admitted");

    // Attempting to implement/override host_op is rejected with invalid_arguments
    let bad_impl: Value = kernel
        .lua()
        .load("return { plugin_op = function() return true end, host_op = function() return false end }")
        .eval()
        .unwrap();
    let err = kernel
        .admit_service(owner, "hybrid", &bad_impl, None, false)
        .err()
        .expect("plugin implementing host_op must be rejected");
    let coded = match &err {
        mlua::Error::ExternalError(arc) => arc.downcast_ref::<mare_shared::errors::Coded>(),
        _ => None,
    };
    assert_eq!(coded.map(|c| c.code), Some("invalid_arguments"), "{err}");
}

#[tokio::test]
async fn root_origin_host_services_do_not_collide_with_same_name_plugins() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let kernel = kernel();
            let lua = kernel.lua();
            let mare = lua.create_table().unwrap();
            let task = lua.create_table().unwrap();
            task.set(
                "token",
                mare_shared::lua::reg::test_sync_fn(lua, |_, ()| {
                    Ok(mare_shared::lua::Token(tokio_util::sync::CancellationToken::new()))
                })
                .unwrap(),
            )
            .unwrap();
            task.set("clock", mare_shared::lua::reg::test_sync_fn(lua, |_, ()| Ok(0.0_f64)).unwrap()).unwrap();
            mare.set("task", task).unwrap();
            let logged_errors = Rc::new(RefCell::new(Vec::<String>::new()));
            let logged_errors_cb = Rc::clone(&logged_errors);
            mare.set(
                "log",
                mare_shared::lua::reg::test_sync_fn(lua, move |_, args: mlua::MultiValue| {
                    let line = args.into_iter().map(|v| format!("{v:?}")).collect::<Vec<_>>().join(" ");
                    if line.contains("ERROR") || line.contains("runtime error") {
                        logged_errors_cb.borrow_mut().push(line);
                    }
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();
            lua.globals().set("mare", mare).unwrap();

            let builtin_contracts: Table = lua
                .load(
                    r#"return {
                            hooks = {
                                methods = {
                                    subscribe = {
                                        doc = "subscribe",
                                        expose = "lua",
                                        params = {
                                            type = "object",
                                            properties = { event = { type = "string" } },
                                            required = { "event" },
                                            additionalProperties = false,
                                        },
                                        order = { "event" },
                                        result = { type = "boolean" },
                                    },
                                },
                            },
                            ["host-probe"] = {
                                methods = {
                                    ping = {
                                        doc = "host ping",
                                        expose = "lua",
                                        provider = "host",
                                        result = { type = "boolean" },
                                    },
                                },
                            },
                        }"#,
                )
                .eval()
                .unwrap();
            kernel.install_service_contracts(builtin_contracts).unwrap();

            let hooks_plugin = crate::PluginSource {
                name_hint: "hooks".into(),
                origin: crate::Origin::User,
                path: None,
                code: Some(br#"return { name = "hooks", apply = function() end }"#),
            };
            let policy_plugin = crate::PluginSource {
                name_hint: "policy".into(),
                origin: crate::Origin::User,
                path: None,
                code: Some(br#"return { name = "policy", apply = function() end }"#),
            };
            let host_probe_plugin = crate::PluginSource {
                name_hint: "host-probe".into(),
                origin: crate::Origin::User,
                path: None,
                code: Some(br#"return { name = "host-probe", apply = function() end }"#),
            };
            let defs = vec![
                kernel.load_def(&hooks_plugin).unwrap(),
                kernel.load_def(&policy_plugin).unwrap(),
                kernel.load_def(&host_probe_plugin).unwrap(),
            ];
            assert!(kernel.merge_defs(defs).1.is_empty());

            let booted = kernel.cordis_boot().unwrap();
            let await_fiber: mlua::Function = lua
                .load(
                    "local cordis = require('cordis'); return function(f) cordis.await(f); return f.state, f.error end",
                )
                .eval()
                .unwrap();
            let (hooks_state, hooks_err): (u8, Option<String>) =
                mare_shared::lua::call_async(lua, &await_fiber, booted.get::<Table>("hooksFiber").unwrap())
                    .await
                    .unwrap();
            let (policy_state, policy_err): (u8, Option<String>) =
                mare_shared::lua::call_async(lua, &await_fiber, booted.get::<Table>("policyFiber").unwrap())
                    .await
                    .unwrap();
            assert_eq!(
                (hooks_state, hooks_err.as_deref()),
                (2, None),
                "HooksService must admit cleanly despite same-name user plugin"
            );
            assert_eq!(
                (policy_state, policy_err.as_deref()),
                (2, None),
                "PolicyService must admit cleanly despite same-name user plugin"
            );

            let rows = kernel.start_with_tree().await.unwrap();
            assert!(kernel.service("hooks").is_some(), "built-in hooks service must be live");
            assert!(kernel.service("policy").is_some(), "built-in policy service must be live");
            assert!(kernel.service("host-probe").is_some(), "built-in host-only service must be live");
            assert!(
                kernel.provided("hooks").is_empty(),
                "root-origin HooksService must not populate external st.provided: {:?}",
                kernel.provided("hooks")
            );
            assert!(
                kernel.provided("policy").is_empty(),
                "root-origin PolicyService must not populate external st.provided: {:?}",
                kernel.provided("policy")
            );
            assert!(
                kernel.provided("host-probe").is_empty(),
                "root-origin host-only service must not populate external st.provided: {:?}",
                kernel.provided("host-probe")
            );
            assert!(kernel.problems().is_empty(), "unexpected kernel problems: {:?}", kernel.problems());
            assert!(
                logged_errors.borrow().is_empty(),
                "unexpected runtime errors logged: {:?}",
                logged_errors.borrow()
            );
            assert!(rows.iter().all(|r| r.state.as_deref() != Some("FAILED")), "no plugin rows should fail: {rows:?}");
            assert!(
                kernel.service_provider("hooks").is_none(),
                "root-origin hooks service must not be misattributed to user plugin"
            );
            assert!(
                kernel.service_provider("policy").is_none(),
                "root-origin policy service must not be misattributed to user plugin"
            );
        })
        .await;
}

fn dup_test_kernel(config: serde_json::Value) -> Kernel {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    let task = lua.create_table().unwrap();
    task.set("clock", mare_shared::lua::reg::test_sync_fn(&lua, |_, ()| Ok(0.0_f64)).unwrap()).unwrap();
    task.set(
        "token",
        mare_shared::lua::reg::test_sync_fn(&lua, |_, ()| {
            Ok(mare_shared::lua::Token(tokio_util::sync::CancellationToken::new()))
        })
        .unwrap(),
    )
    .unwrap();
    mare.set("task", task).unwrap();
    mare.set("log", mare_shared::lua::reg::test_sync_fn(&lua, |_, _: mlua::MultiValue| Ok(())).unwrap()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    Kernel::new(lua, config).unwrap()
}

#[tokio::test]
async fn runtime_duplicate_provider_does_not_fail_first_provider_admission() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let kernel = dup_test_kernel(serde_json::json!({}));
            let def1 = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "p1".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(
                        br#"return {
                                name = "p1",
                                provide = { "dup_svc" },
                                contracts = {
                                    dup_svc = {
                                        doc = "First provider contract",
                                        methods = { ping = { doc = "ping", result = { type = "string" } } },
                                    },
                                },
                                apply = function(ctx)
                                    local cordis = require("cordis")
                                    local S = cordis.class("Dup1", mare.Service)
                                    function S:constructor(sctx) S.super.constructor(self, sctx, "dup_svc") end
                                    function S:ping() return "from-p1" end
                                    ctx:plugin(S)
                                end,
                            }"#,
                    ),
                })
                .unwrap();
            let def2 = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "p2".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(
                        br#"return {
                                name = "p2",
                                provide = { "dup_svc" },
                                contracts = {
                                    dup_svc = {
                                        doc = "Second provider contract",
                                        methods = { ping = { doc = "ping", result = { type = "string" } } },
                                    },
                                },
                                apply = function(ctx)
                                    local cordis = require("cordis")
                                    local S = cordis.class("Dup2", mare.Service)
                                    function S:constructor(sctx) S.super.constructor(self, sctx, "dup_svc") end
                                    function S:ping() return "from-p2" end
                                    ctx:plugin(S)
                                end,
                            }"#,
                    ),
                })
                .unwrap();
            kernel.set_defs(vec![def1, def2]);
            let rows = kernel.start_with_tree().await.unwrap();
            let p1 = rows.iter().find(|r| r.id == "p1").expect("p1 row");
            assert_eq!(p1.state.as_deref(), Some("ACTIVE"), "p1 must start cleanly: {p1:?}");
            assert!(kernel.service("dup_svc").is_some(), "dup_svc must be provided by p1");
            assert!(
                kernel.problems().iter().any(|p| p.contains("p2") && p.contains("p1")),
                "expected runtime duplicate refusal problem: {:?}",
                kernel.problems()
            );
        })
        .await;
}

#[tokio::test]
async fn disabled_duplicate_provider_does_not_fail_enabled_provider_admission() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let kernel = dup_test_kernel(serde_json::json!({ "plugins": { "p1": { "enabled": false } } }));
            let def1 = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "p1".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(
                        br#"return {
                                name = "p1",
                                provide = { "dup_svc" },
                                contracts = {
                                    dup_svc = {
                                        doc = "Disabled provider contract",
                                        methods = { ping = { doc = "ping", result = { type = "string" } } },
                                    },
                                },
                                apply = function() end,
                            }"#,
                    ),
                })
                .unwrap();
            let def2 = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "p2".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(
                        br#"return {
                                name = "p2",
                                provide = { "dup_svc" },
                                contracts = {
                                    dup_svc = {
                                        doc = "Enabled provider contract",
                                        methods = { ping = { doc = "ping", result = { type = "string" } } },
                                    },
                                },
                                apply = function(ctx)
                                    local cordis = require("cordis")
                                    local S = cordis.class("Dup2", mare.Service)
                                    function S:constructor(sctx) S.super.constructor(self, sctx, "dup_svc") end
                                    function S:ping() return "from-p2" end
                                    ctx:plugin(S)
                                end,
                            }"#,
                    ),
                })
                .unwrap();
            kernel.set_defs(vec![def1, def2]);
            let rows = kernel.start_with_tree().await.unwrap();
            let p1 = rows.iter().find(|r| r.id == "p1").expect("p1 row");
            let p2 = rows.iter().find(|r| r.id == "p2").expect("p2 row");
            assert!(p1.disabled, "p1 must remain config-disabled: {p1:?}");
            assert_eq!(p2.state.as_deref(), Some("ACTIVE"), "enabled p2 must start cleanly: {p2:?}");
            assert!(kernel.service("dup_svc").is_some(), "dup_svc must be provided by enabled p2");
            assert!(
                !kernel.problems().iter().any(|p| p.contains("multiple declared contracts")),
                "config-disabled p1 must not trigger multiple declared contracts: {:?}",
                kernel.problems()
            );
        })
        .await;
}

#[tokio::test]
async fn disabled_plugin_events_remain_subscribable_and_set_config_refreshes_provider_cache() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let kernel = dup_test_kernel(serde_json::json!({ "plugins": { "p_ev": { "enabled": false } } }));
            let def_ev = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "p_ev".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(
                        br#"return {
                                name = "p_ev",
                                provide = { "ev_svc" },
                                contracts = {
                                    ev_svc = {
                                        doc = "Event source contract",
                                        methods = { ping = { doc = "ping", result = { type = "string" } } },
                                        events = {
                                            notice = {
                                                doc = "Declared notice event",
                                                mode = "emit",
                                                expose = "lua",
                                                data = { type = "object", properties = {}, additionalProperties = false },
                                            },
                                        },
                                    },
                                },
                                apply = function() end,
                            }"#,
                    ),
                })
                .unwrap();
            let def_sub = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "p_sub".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(
                        br#"return {
                                name = "p_sub",
                                inject = { "bus" },
                                apply = function(ctx)
                                    ctx:on("ev_svc/notice", function() end)
                                end,
                            }"#,
                    ),
                })
                .unwrap();
            kernel.set_defs(vec![def_ev, def_sub]);
            let rows = kernel.start_with_tree().await.unwrap();
            let p_sub = rows.iter().find(|r| r.id == "p_sub").expect("p_sub row");
            assert_eq!(p_sub.state.as_deref(), Some("ACTIVE"), "subscriber must start ACTIVE: {p_sub:?}");
            assert!(
                kernel.event_spec("ev_svc/notice").is_some(),
                "events from disabled plugins must stay in contract_events_cache"
            );
            assert!(
                kernel.declared_contract("ev_svc").is_none(),
                "disabled plugin must not supply provider contract while disabled"
            );

            kernel.set_config(serde_json::json!({}));
            assert!(
                kernel.declared_contract("ev_svc").is_some(),
                "set_config enabling p_ev must refresh enabled_provider_defs cache"
            );
        })
        .await;
}

#[tokio::test]
async fn enabled_event_spec_takes_precedence_over_disabled_plugin_event_spec() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let kernel = dup_test_kernel(serde_json::json!({ "plugins": { "p_off": { "enabled": false } } }));
            let def_off = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "p_off".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(
                        br#"return {
                                name = "p_off",
                                provide = { "shared_ev" },
                                contracts = {
                                    shared_ev = {
                                        doc = "Disabled contract",
                                        methods = { ping = { doc = "ping", result = { type = "string" } } },
                                        events = {
                                            tick = {
                                                doc = "From disabled",
                                                mode = "emit",
                                                expose = "lua",
                                                data = { type = "object", properties = {}, additionalProperties = false },
                                            },
                                        },
                                    },
                                },
                                apply = function() end,
                            }"#,
                    ),
                })
                .unwrap();
            let def_on = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "p_on".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(
                        br#"return {
                                name = "p_on",
                                provide = { "shared_ev" },
                                contracts = {
                                    shared_ev = {
                                        doc = "Enabled contract",
                                        methods = { ping = { doc = "ping", result = { type = "string" } } },
                                        events = {
                                            tick = {
                                                doc = "From enabled",
                                                mode = "serial",
                                                expose = "both",
                                                delivery = "lossy",
                                                ignorable = true,
                                                example = {},
                                                data = { type = "object", properties = {}, additionalProperties = false },
                                            },
                                        },
                                    },
                                },
                                apply = function() end,
                            }"#,
                    ),
                })
                .unwrap();
            kernel.set_defs(vec![def_off, def_on]);
            let spec = kernel.event_spec("shared_ev/tick").expect("event_spec must exist");
            assert_eq!(spec.mode, mare_protocol::EventMode::Serial);
            assert_eq!(spec.expose, crate::dispatch::contracts::EventReach::Both);
        })
        .await;
}

#[tokio::test]
async fn enabled_duplicate_contract_providers_admit_first_and_refuse_second_at_runtime() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let kernel = dup_test_kernel(serde_json::json!({}));
            let def1 = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "p1".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(
                        br#"return {
                                name = "p1",
                                provide = { "dup_svc" },
                                contracts = {
                                    dup_svc = {
                                        doc = "First enabled provider",
                                        methods = { ping = { doc = "ping", result = { type = "string" } } },
                                    },
                                },
                                apply = function(ctx)
                                    local cordis = require("cordis")
                                    local S = cordis.class("Dup1Live", mare.Service)
                                    function S:constructor(sctx) S.super.constructor(self, sctx, "dup_svc") end
                                    function S:ping() return "from-p1" end
                                    ctx:plugin(S)
                                end,
                            }"#,
                    ),
                })
                .unwrap();
            let def2 = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "p2".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(
                        br#"return {
                                name = "p2",
                                provide = { "dup_svc" },
                                contracts = {
                                    dup_svc = {
                                        doc = "Second enabled provider",
                                        methods = {
                                            ping = { doc = "ping", result = { type = "string" } },
                                            extra = { doc = "extra", optional = true, result = { type = "string" } },
                                        },
                                    },
                                },
                                apply = function(ctx)
                                    local cordis = require("cordis")
                                    local S = cordis.class("Dup2Live", mare.Service)
                                    function S:constructor(sctx) S.super.constructor(self, sctx, "dup_svc") end
                                    function S:ping() return "from-p2" end
                                    ctx:plugin(S)
                                end,
                            }"#,
                    ),
                })
                .unwrap();
            kernel.set_defs(vec![def1, def2]);
            let rows = kernel.start_with_tree().await.unwrap();
            let p1 = rows.iter().find(|r| r.id == "p1").expect("p1 row");
            assert_eq!(p1.state.as_deref(), Some("ACTIVE"), "first provider p1 must start cleanly: {p1:?}");
            use mlua::ObjectLike as _;
            let svc = kernel.service("dup_svc").expect("dup_svc must be live from p1");
            assert_eq!(svc.as_table().expect("dup_svc table").call_method::<String>("ping", ()).unwrap(), "from-p1");
            let doc = {
                let st = kernel.st();
                super::contract_for(&st, "dup_svc").and_then(|c| c.doc.clone())
            };
            assert_eq!(doc.as_deref(), Some("First enabled provider"));
            let problems = kernel.problems();
            assert!(
                problems.iter().any(|p| p.contains("p2") && p.contains("p1")),
                "expected runtime already_provided diagnostic naming both p2 and p1: {problems:?}"
            );
            assert!(
                !problems.iter().any(|p| p.contains("multiple declared contracts")),
                "duplicate providers must resolve via Cordis runtime slot instead of admission refusal: {problems:?}"
            );
        })
        .await;
}
