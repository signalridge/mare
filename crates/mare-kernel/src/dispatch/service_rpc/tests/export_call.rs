//! JSON export calls: validation, cancellation, commit points, caller state and exec ctx.
use super::*;

#[tokio::test]
async fn caller_and_provider_cancel_during_registration_export_release_disposer() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let caller = k.open_owner("caller", "user").unwrap();
            let caller_cancel = k.st().ctxs.get(&caller).unwrap().cancel.clone();
            let provider = k.open_owner("provider", "user").unwrap();
            let cancel_fn = mare_shared::lua::reg::test_sync_fn(k.lua(), move |_, ()| {
                caller_cancel.cancel();
                Ok(())
            })
            .unwrap();
            k.lua().globals().set("CANCEL_CALLER", cancel_fn).unwrap();
            let k_prov = k.clone();
            let cancel_provider_fn = mare_shared::lua::reg::test_sync_fn(k.lua(), move |_, ()| {
                k_prov.st().services.get("cancel-svc").unwrap().lifetime.cancel();
                Ok(())
            })
            .unwrap();
            k.lua().globals().set("CANCEL_PROVIDER", cancel_provider_fn).unwrap();
            let value: Table = k
                .lua()
                .load(
                    r#"RELEASED = 0
                           local d = setmetatable({}, { __call = function() RELEASED = RELEASED + 1 end })
                           return {
                               reg_caller = function() CANCEL_CALLER(); return d end,
                               reg_provider = function() CANCEL_PROVIDER(); return d end,
                           }"#,
                )
                .eval()
                .unwrap();
            let options: Table = k
                .lua()
                .load(
                    "{ contract = { methods = { reg_caller = { doc = 'r', expose = 'both', registration = true }, \
                         reg_provider = { doc = 'p', expose = 'both', registration = true } } } }",
                )
                .eval()
                .unwrap();
            let admitted =
                k.admit_service(provider, "cancel-svc", &Value::Table(value.clone()), Some(options), false).unwrap();
            let _seq = k.register_admitted(provider, "cancel-svc", Value::Table(value), admitted).unwrap();

            let err = k
                .call_service_export(caller, None, "cancel-svc", "reg_caller", json!({}), CancellationToken::new())
                .await
                .unwrap_err();
            assert!(matches!(err, ServiceCallError::CallerDisposed), "{err}");
            assert_eq!(k.lua().load("return RELEASED").eval::<i64>().unwrap(), 1);

            let caller2 = k.open_owner("caller2", "user").unwrap();
            let err = k
                .call_service_export(caller2, None, "cancel-svc", "reg_provider", json!({}), CancellationToken::new())
                .await
                .unwrap_err();
            assert!(matches!(err, ServiceCallError::Unavailable), "{err}");
            assert_eq!(k.lua().load("return RELEASED").eval::<i64>().unwrap(), 2);
        })
        .await;
}

#[tokio::test]
async fn call_service_export_validates_and_returns_raw_result_for_transport_projection() {
    use std::sync::{Arc, atomic::AtomicBool};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let flag = Arc::new(AtomicBool::new(true));
            let marker = "[[mare-value:00000000-0000-4000-8000-000000000001]]";
            mare_shared::wire_projection::install(
                k.lua(),
                mare_shared::wire_projection::WireProjector::new(
                    flag,
                    Arc::new(move |val| {
                        if let Some(s) = val.get("text").and_then(serde_json::Value::as_str) {
                            val["text"] = serde_json::Value::String(s.replace("S4", marker));
                        }
                    }),
                    Arc::new(move |s| s.replace("S4", marker)),
                    Arc::new(|b| b.to_vec()),
                    Arc::new(|| Box::new(crate::test_support::NoopByteStream)),
                ),
            );
            let caller = k.open_owner("caller", "user").unwrap();
            let provider = k.open_owner("provider", "user").unwrap();
            let value: Table = k
                .lua()
                .load(
                    r#"return {
                            short_ok = function() return { text = "S4" } end,
                            too_long = function() return { text = "WRONG" } end,
                        }"#,
                )
                .eval()
                .unwrap();
            let options: Table = k
                .lua()
                .load(
                    r#"{ contract = { methods = {
                            short_ok = {
                                doc = "short",
                                expose = "both",
                                result = {
                                    type = "object",
                                    properties = { text = { type = "string", enum = { "S4" } } },
                                    required = { "text" },
                                    additionalProperties = false,
                                },
                            },
                            too_long = {
                                doc = "long",
                                expose = "both",
                                result = {
                                    type = "object",
                                    properties = { text = { type = "string", enum = { "S4" } } },
                                    required = { "text" },
                                    additionalProperties = false,
                                },
                            },
                        } } }"#,
                )
                .eval()
                .unwrap();
            let admitted =
                k.admit_service(provider, "bounded-svc", &Value::Table(value.clone()), Some(options), false).unwrap();
            let _seq = k.register_admitted(provider, "bounded-svc", Value::Table(value), admitted).unwrap();

            // Raw value "S4" is validated here; its transport owns the wire projection.
            let out = k
                .call_service_export(caller, None, "bounded-svc", "short_ok", json!({}), CancellationToken::new())
                .await
                .expect("valid raw result must not fail maxLength schema after projection");
            assert_eq!(out["text"], "S4");

            // Genuinely oversized raw value still fails result validation.
            let err = k
                .call_service_export(caller, None, "bounded-svc", "too_long", json!({}), CancellationToken::new())
                .await
                .unwrap_err();
            assert!(matches!(err, ServiceCallError::Result(_)), "{err}");
        })
        .await;
}

#[tokio::test]
async fn allow_provider_reload_guard_resets_flag_on_drop() {
    let cell = Rc::new(Cell::new(false));
    let state = RefCell::new(ExportCallState { allow_provider_reload: cell.clone() });
    EXPORT_CALL
        .scope(state, async {
            assert!(!cell.get());
            {
                let _guard = allow_provider_reload();
                assert!(cell.get(), "guard must set allow_provider_reload = true inside scope");
            }
            assert!(!cell.get(), "guard must reset allow_provider_reload = false on drop");
        })
        .await;
}

#[tokio::test]
async fn call_service_export_with_id_and_per_call_token_cancellation_and_update_drain() {
    use std::cell::RefCell;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let caller = k.open_owner("caller", "user").unwrap();
            let provider = k.open_owner("provider", "user").unwrap();
            let work_fn: RefCell<Option<Function>> = RefCell::new(None);
            let holder = Rc::new(work_fn);
            let holder_for_reg = holder.clone();
            let reg_fn = mare_shared::lua::reg::test_sync_fn(k.lua(), move |lua, (_self, opts): (Value, Table)| {
                let cb: Function = opts.get("cb")?;
                *holder_for_reg.borrow_mut() = Some(cb);
                mare_shared::lua::reg::test_sync_fn(lua, |_, ()| Ok(()))
            })
            .unwrap();
            let value = k.lua().create_table().unwrap();
            value.set("reg", reg_fn).unwrap();
            let options: Table = k
                .lua()
                .load(
                    r#"{ contract = { methods = {
                            reg = {
                                doc = "register cb",
                                expose = "both",
                                registration = true,
                                order = { "..." },
                                callbacks = {
                                    cb = {
                                        type = "fun(v: string): { ok: boolean }",
                                        params = { type = "object", properties = { v = { type = "string" } }, required = { "v" }, additionalProperties = false },
                                        order = { "v" },
                                        result = { type = "object", properties = { ok = { type = "boolean" } }, required = { "ok" }, additionalProperties = false },
                                        update = { type = "object", properties = { chunk = { type = "string" } }, required = { "chunk" }, additionalProperties = false },
                                    },
                                },
                            },
                        } } }"#,
                )
                .eval()
                .unwrap();
            let admitted = k.admit_service(provider, "cb-svc", &Value::Table(value.clone()), Some(options), false).unwrap();
            let _seq = k.register_admitted(provider, "cb-svc", Value::Table(value), admitted).unwrap();

            #[derive(Default)]
            struct MockChannel {
                seen_reg: RefCell<Option<String>>,
                drop_hang: std::rc::Rc<std::cell::Cell<bool>>,
            }
            struct DropFlag(std::rc::Rc<std::cell::Cell<bool>>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.set(true);
                }
            }
            impl CallbackChannel for MockChannel {
                fn call(
                    &self,
                    registration_id: String,
                    _callback: String,
                    _call_id: Option<String>,
                    arguments: Json,
                    update: Option<tokio::sync::mpsc::Sender<Json>>,
                ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Json, ServiceCallError>>>> {
                    *self.seen_reg.borrow_mut() = Some(registration_id);
                    let v = arguments.get("v").and_then(Json::as_str).unwrap_or_default().to_owned();
                    let drop_hang = self.drop_hang.clone();
                    Box::pin(async move {
                        if v == "hang" {
                            let _guard = DropFlag(drop_hang);
                            std::future::pending::<Result<Json, ServiceCallError>>().await
                        } else {
                            if let Some(tx) = update {
                                let _ = tx.send(json!({ "chunk": "u1" })).await;
                                let _ = tx.send(json!({ "chunk": "u2" })).await;
                            }
                            Ok(json!({ "ok": true }))
                        }
                    })
                }
            }
            let ch = Rc::new(MockChannel::default());
            k.set_callback_channel(caller, Some(ch.clone()));

            let out = k
                .call_service_export_with_id(
                    caller,
                    None,
                    "cb-svc",
                    "reg",
                    json!({ "callbacks": ["cb"] }),
                    CancellationToken::new(),
                    Some("logical-42".into()),
                )
                .await
                .unwrap();
            assert_eq!(out["registration_id"], "logical-42");

            let cb = holder.borrow().clone().unwrap();
            let seen_updates = Rc::new(RefCell::new(Vec::<String>::new()));
            let seen_updates_fn = seen_updates.clone();
            let on_update = mare_shared::lua::reg::test_sync_fn(k.lua(), move |_, partial: Table| {
                seen_updates_fn.borrow_mut().push(partial.get::<String>("chunk")?);
                Ok(())
            })
            .unwrap();
            let token = mare_shared::lua::Token(CancellationToken::new());
            let res: Table = cb.call_async(("run", on_update.clone(), token.clone())).await.unwrap();
            assert!(res.get::<bool>("ok").unwrap());
            assert_eq!(*seen_updates.borrow(), vec!["u1", "u2"]);
            assert_eq!(ch.seen_reg.borrow().as_deref(), Some("logical-42"));

            // Per-call Token cancels an in-flight callback cleanly without cancelling registration.
            let call_cancel = CancellationToken::new();
            let call_token = mare_shared::lua::Token(call_cancel.clone());
            let fut = cb.call_async::<Table>(("hang", on_update, call_token));
            tokio::pin!(fut);
            let wake = tokio::time::sleep(std::time::Duration::from_millis(20));
            tokio::pin!(wake);
            tokio::select! {
                _ = &mut fut => panic!("hang callback should still be pending"),
                _ = &mut wake => {}
            }
            call_cancel.cancel();
            let err = fut.await.unwrap_err();
            assert!(err.to_string().contains("cancelled"), "{err}");
            assert!(ch.drop_hang.get(), "cancelled callback future must drop promptly");

            // Registration remains alive for a subsequent call (including trailing nil optional args).
            let res2: Table = cb.call_async(("after", Value::Nil, Value::Nil)).await.unwrap();
            assert!(res2.get::<bool>("ok").unwrap());
        })
        .await;
}

#[tokio::test]
async fn call_committed_isolates_identical_ids_across_kernels() {
    let k1 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let k2 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    assert_ne!(k1.id(), k2.id(), "distinct kernels must have distinct ids");

    // 1. Plugin provider commit mark must not fire when invoked with another kernel's id,
    //    even when the active owner id matches `provider_owner`.
    let plugin_committed = Rc::new(Cell::new(false));
    CALL_COMMITTED
        .scope(
            CallCommitted {
                kernel_id: k1.id(),
                provider_owner: 7,
                caller: 42,
                is_host_provider: false,
                committed: plugin_committed.clone(),
            },
            crate::plugins::prims::in_owner(Some(7), async {
                mark_service_call_committed(k2.id());
                assert!(!plugin_committed.get(), "different kernel id must not flip plugin committed");
                mark_service_call_committed(k1.id());
                assert!(plugin_committed.get(), "matching kernel id and provider owner must flip committed");
            }),
        )
        .await;

    // 2. Host export direct check and commit mark must both require matching kernel id.
    let host_committed = Rc::new(Cell::new(false));
    CALL_COMMITTED
        .scope(
            CallCommitted {
                kernel_id: k1.id(),
                provider_owner: 1,
                caller: 42,
                is_host_provider: true,
                committed: host_committed.clone(),
            },
            crate::plugins::prims::in_owner(Some(42), async {
                assert!(is_direct_host_export_call(k1.id()));
                assert!(!is_direct_host_export_call(k2.id()), "different kernel id must not match direct host call");
                mark_host_service_call_committed(k2.id());
                assert!(!host_committed.get(), "different kernel id must not flip host committed");
                mark_host_service_call_committed(k1.id());
                assert!(host_committed.get(), "matching kernel id must flip host committed");
            }),
        )
        .await;
}

#[tokio::test]
async fn tool_body_calling_exported_service_retains_exec_ctx_after_call_binding_drop() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();
            let provider = k.open_owner("demo_provider", "user").unwrap();
            let caller = k.open_owner("demo_caller", "user").unwrap();

            let options_tbl: Table = lua
                .load(
                    r#"return {
                            contract = {
                                methods = {
                                    ping = {
                                        doc = "echo active tool tag",
                                        expose = "both",
                                        result = { type = "string" },
                                    },
                                },
                            },
                        }"#,
                )
                .eval()
                .unwrap();
            let impl_tbl = lua.create_table().unwrap();
            impl_tbl
                .set(
                    "ping",
                    mare_shared::lua::reg::test_sync_fn(lua, |lua, _self: Value| {
                        Ok(mare_shared::exec_ctx::current(lua)
                            .and_then(|t| t.get::<String>("tool").ok())
                            .unwrap_or_else(|| "none".to_string()))
                    })
                    .unwrap(),
                )
                .unwrap();
            let val = Value::Table(impl_tbl);
            let admitted = k.admit_service(provider, "demo_rpc", &val, Some(options_tbl), false).unwrap();
            k.register_admitted(provider, "demo_rpc", val, admitted).unwrap();

            // Expose `invoke_export()` to Lua so a tool body running inside `exec_ctx::run_in`
            // can invoke `call_service_export` and verify its own tag survives CallBinding drop.
            let k_call = k.clone();
            let invoke_export = mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                let k_call = k_call.clone();
                async move {
                    let res = k_call
                        .call_service_export(caller, None, "demo_rpc", "ping", json!({}), CancellationToken::new())
                        .await
                        .map_err(|e| mlua::Error::runtime(format!("{e:?}")))?;
                    Ok(res.as_str().unwrap_or_default().to_string())
                }
            })
            .unwrap();
            let current_tag = mare_shared::lua::reg::test_sync_fn(lua, |lua, ()| {
                Ok(mare_shared::exec_ctx::current(lua)
                    .and_then(|t| t.get::<String>("tool").ok())
                    .unwrap_or_else(|| "none".to_string()))
            })
            .unwrap();

            let tool_body: Function = lua
                .load(
                    r#"local invoke_export, current_tag = ...
                        return function()
                            local before = current_tag()
                            local during = invoke_export()
                            local after = current_tag()
                            return before, during, after
                        end"#,
                )
                .call((invoke_export, current_tag))
                .unwrap();
            let tool_ctx = lua.create_table().unwrap();
            tool_ctx.set("tool", "bash").unwrap();
            let vals = mare_shared::exec_ctx::run_in(lua, tool_ctx, tool_body, mlua::MultiValue::new()).await.unwrap();
            let mut it = vals.into_iter().map(|v| match v {
                Value::String(s) => s.to_str().unwrap().to_string(),
                other => panic!("expected string, got {other:?}"),
            });
            assert_eq!(it.next().as_deref(), Some("bash"), "tag before service call");
            assert_eq!(it.next().as_deref(), Some("bash"), "tag propagated into exported service");
            assert_eq!(
                it.next().as_deref(),
                Some("bash"),
                "tool body must retain its exec_ctx tag after CallBinding drops"
            );

            // Untagged caller remains untagged after CallBinding drops.
            let untagged = k
                .call_service_export(caller, None, "demo_rpc", "ping", json!({}), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(untagged, json!("none"));
            assert!(mare_shared::exec_ctx::current(lua).is_none());
        })
        .await;
}

#[tokio::test]
async fn committed_lua_provider_completes_when_caller_disposed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();
            let provider = k.open_owner("demo_commit_provider", "user").unwrap();
            let options_tbl: Table = lua
                .load(
                    r#"return {
                            contract = {
                                methods = {
                                    write = {
                                        doc = "commit-guarded write",
                                        expose = "both",
                                        params = { type = "object", properties = { commit = { type = "boolean" } }, required = { "commit" }, additionalProperties = false },
                                        order = { "commit" },
                                        result = { type = "boolean" },
                                    },
                                },
                            },
                        }"#,
                )
                .eval()
                .unwrap();

            let entered = std::rc::Rc::new(tokio::sync::Notify::new());
            let release = std::rc::Rc::new(tokio::sync::Notify::new());
            let published = std::rc::Rc::new(Cell::new(false));
            let k_id = k.id();
            let entered_fn = entered.clone();
            let release_fn = release.clone();
            let published_fn = published.clone();
            let impl_tbl = lua.create_table().unwrap();
            impl_tbl
                .set(
                    "write",
                    mare_shared::lua::reg::test_async_fn(lua, move |_, (_self, commit): (Value, bool)| {
                        let entered = entered_fn.clone();
                        let release = release_fn.clone();
                        let published = published_fn.clone();
                        async move {
                            if commit {
                                crate::plugins::prims::in_owner(Some(provider), async {
                                    mark_service_call_committed(k_id);
                                })
                                .await;
                            }
                            entered.notify_waiters();
                            release.notified().await;
                            published.set(true);
                            Ok(true)
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            let val = Value::Table(impl_tbl);
            let admitted = k.admit_service(provider, "demo_commit", &val, Some(options_tbl), false).unwrap();
            k.register_admitted(provider, "demo_commit", val, admitted).unwrap();

            // 1. Committed Lua provider call must finish publishing even when caller ctx is disposed.
            let caller1 = k.open_owner("rpc-conn-1", "user").unwrap();
            let k1 = k.clone();
            let task1 = tokio::task::spawn_local(async move {
                k1.call_service_export(
                    caller1,
                    None,
                    "demo_commit",
                    "write",
                    json!({ "commit": true }),
                    CancellationToken::new(),
                )
                .await
            });
            entered.notified().await;
            let _ = k.dispose_ctx_defer_callbacks(caller1).await;
            release.notify_waiters();
            let res1 = task1.await.unwrap();
            assert_eq!(res1.expect("committed Lua call must finish after caller_cancel"), json!(true));
            assert!(published.get(), "post-commit publish must run to completion");

            // 2. Uncommitted Lua provider call is still aborted with CallerDisposed when caller ctx is disposed.
            published.set(false);
            let caller2 = k.open_owner("rpc-conn-2", "user").unwrap();
            let k2 = k.clone();
            let task2 = tokio::task::spawn_local(async move {
                k2.call_service_export(
                    caller2,
                    None,
                    "demo_commit",
                    "write",
                    json!({ "commit": false }),
                    CancellationToken::new(),
                )
                .await
            });
            entered.notified().await;
            let _ = k.dispose_ctx_defer_callbacks(caller2).await;
            let res2 = task2.await.unwrap();
            assert!(
                matches!(res2, Err(ServiceCallError::CallerDisposed)),
                "uncommitted Lua call must still abort with CallerDisposed: {res2:?}"
            );
            assert!(!published.get(), "uncommitted call must not run post-barrier code");
        })
        .await;
}
