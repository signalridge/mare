//! Registration slot lifecycle: reserve, commit hooks, abort, release, queue and retry.
use super::*;

#[tokio::test]
async fn hold_registration_releases_callable_table_and_reports_failing_disposer_for_disposed_owner() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let owner = k.open_owner("gone-caller", "user").unwrap();
            let pending_disposer = k.reserve_registration(owner, None).unwrap();
            let pending_failing = k.reserve_registration(owner, None).unwrap();
            k.dispose_ctx(owner).await;

            // Missing/disposed owner runs the callable-table disposer immediately instead of keeping it.
            let disposer: Value = k
                .lua()
                .load("RELEASED = 0; return setmetatable({}, { __call = function() RELEASED = RELEASED + 1 end })")
                .eval()
                .unwrap();
            let err = k.hold_registration(pending_disposer, "svc", disposer).await.unwrap_err();
            assert!(matches!(err, ServiceCallError::CallerDisposed), "{err}");
            assert_eq!(k.lua().load("return RELEASED").eval::<i64>().unwrap(), 1);

            // Disposer failure on undelivered cleanup is reported via notify_error, not swallowed.
            let failing: Value = k.lua().load("return function() error('UNDELIVERED-BOOM') end").eval().unwrap();
            let err = k.hold_registration(pending_failing, "svc", failing).await.unwrap_err();
            assert!(matches!(err, ServiceCallError::CallerDisposed), "{err}");
            let problems = k.problems().join("\n");
            assert!(problems.contains("UNDELIVERED-BOOM"), "{problems}");
        })
        .await;
}

#[tokio::test]
async fn registration_context_injects_unspoofable_id_for_lua_and_rpc() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();
            let provider = k.open_owner("reg_ctx_provider", "user").unwrap();
            let rpc_caller = k.open_owner("reg_ctx_rpc_caller", "user").unwrap();
            let options_tbl: Table = lua
                .load(
                    r#"return {
                            contract = {
                                methods = {
                                    watch = {
                                        doc = "watch with kernel registration context",
                                        expose = "both",
                                        registration = true,
                                        registration_context = true,
                                        params = {
                                            type = "object",
                                            properties = { path = { type = "string" } },
                                            required = { "path" },
                                            additionalProperties = false,
                                        },
                                        order = { "path" },
                                    },
                                },
                            },
                        }"#,
                )
                .eval()
                .unwrap();
            let seen_ids = std::rc::Rc::new(RefCell::new(Vec::<String>::new()));
            let seen_for_impl = seen_ids.clone();
            let dispose_runs = std::rc::Rc::new(Cell::new(0usize));
            let dispose_runs_impl = dispose_runs.clone();
            let gate = std::rc::Rc::new(tokio::sync::Notify::new());
            let gate_impl = gate.clone();
            let impl_tbl = lua.create_table().unwrap();
            impl_tbl
                .set(
                    "watch",
                    mare_shared::lua::reg::test_sync_fn(
                        lua,
                        move |lua, (_self, path, reg): (Value, String, Value)| {
                            assert_eq!(path, "src");
                            let reg_tbl = reg.as_table().expect("expected registration context table");
                            let id: String = reg_tbl.get("id").expect("expected registration.id string");
                            seen_for_impl.borrow_mut().push(id);
                            let runs = dispose_runs_impl.clone();
                            let g = gate_impl.clone();
                            mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                                let runs = runs.clone();
                                let g = g.clone();
                                async move {
                                    runs.set(runs.get() + 1);
                                    g.notified().await;
                                    Ok(())
                                }
                            })
                        },
                    )
                    .unwrap(),
                )
                .unwrap();
            let val = Value::Table(impl_tbl);
            let admitted = k.admit_service(provider, "reg_ctx_svc", &val, Some(options_tbl), false).unwrap();
            k.register_admitted(provider, "reg_ctx_svc", val, admitted).unwrap();

            // 1. RPC path: unspoofable ID injected as trailing RegistrationContext.
            let res = k
                .call_service_export_with_id(
                    rpc_caller,
                    None,
                    "reg_ctx_svc",
                    "watch",
                    json!({ "path": "src" }),
                    CancellationToken::new(),
                    Some("reserved-watch-1".to_string()),
                )
                .await
                .unwrap();
            assert_eq!(res, json!({ "registration_id": "reserved-watch-1" }));
            assert_eq!(&*seen_ids.borrow(), &["reserved-watch-1"]);
            gate.notify_waiters();
            let rel_task = k.release_registration(rpc_caller, "reserved-watch-1");
            tokio::pin!(rel_task);
            tokio::select! {
                biased;
                r = &mut rel_task => assert!(r.unwrap()),
                _ = async { tokio::task::yield_now().await; gate.notify_waiters(); } => {
                    assert!(rel_task.await.unwrap());
                }
            }
            assert_eq!(dispose_runs.get(), 1);

            // 2. Lua caller path via real `mare.Service` plugin + consumer plugin:
            // receives `(dispose, registration_id)`, fires `on_commit` only after commit completes,
            // and serializes concurrent `dispose()` calls through kernel `release_registration_for_lua`.
            let k2 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua2 = k2.lua();
            let mare_tbl = lua2.create_table().unwrap();
            let task_tbl = lua2.create_table().unwrap();
            task_tbl
                .set(
                    "token",
                    mare_shared::lua::reg::test_sync_fn(lua2, |_, ()| {
                        Ok(mare_shared::lua::Token(tokio_util::sync::CancellationToken::new()))
                    })
                    .unwrap(),
                )
                .unwrap();
            task_tbl.set("clock", mare_shared::lua::reg::test_sync_fn(lua2, |_, ()| Ok(0.0_f64)).unwrap()).unwrap();
            mare_tbl.set("task", task_tbl).unwrap();
            mare_tbl
                .set("log", mare_shared::lua::reg::test_sync_fn(lua2, |_, _: mlua::MultiValue| Ok(())).unwrap())
                .unwrap();

            let trace2 = std::rc::Rc::new(RefCell::new(Vec::<String>::new()));
            let disp_runs2 = std::rc::Rc::new(Cell::new(0usize));
            let fail_once2 = std::rc::Rc::new(Cell::new(true));
            let gate2 = std::rc::Rc::new(tokio::sync::Notify::new());
            let trace_prov = trace2.clone();
            let runs_prov = disp_runs2.clone();
            let fail_prov = fail_once2.clone();
            let g2 = gate2.clone();
            let probe_tbl = lua2.create_table().unwrap();
            probe_tbl
                .set(
                    "push_trace",
                    mare_shared::lua::reg::test_sync_fn(lua2, move |_, (_self, s): (Value, String)| {
                        trace_prov.borrow_mut().push(s);
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            probe_tbl
                .set(
                    "wait_dispose",
                    mare_shared::lua::reg::test_async_fn(lua2, move |_, _self: Value| {
                        let runs = runs_prov.clone();
                        let fail = fail_prov.clone();
                        let g = g2.clone();
                        async move {
                            runs.set(runs.get() + 1);
                            if fail.get() {
                                g.notified().await;
                                fail.set(false);
                                return Err(mlua::Error::runtime("disposer failed once"));
                            }
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            let saved_dispose: std::rc::Rc<RefCell<Option<Function>>> = std::rc::Rc::new(RefCell::new(None));
            let saved_disp_set = saved_dispose.clone();
            probe_tbl
                .set(
                    "save_dispose",
                    mare_shared::lua::reg::test_sync_fn(lua2, move |_, (_self, f): (Value, Function)| {
                        *saved_disp_set.borrow_mut() = Some(f);
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            mare_tbl.set("_PROBE", probe_tbl).unwrap();
            lua2.globals().set("mare", mare_tbl).unwrap();

            let prov_src = crate::PluginSource {
                name_hint: "reg_ctx_prov".into(),
                origin: crate::Origin::Builtin,
                path: None,
                code: Some(
                    br#"return {
                            name = "reg_ctx_prov",
                            provide = { "watch_svc" },
                            contracts = {
                                watch_svc = {
                                    methods = {
                                        watch = {
                                            doc = "watch with registration_context",
                                            expose = "both",
                                            registration = true,
                                            registration_context = true,
                                            params = {
                                                type = "object",
                                                properties = { path = { type = "string" } },
                                                required = { "path" },
                                                additionalProperties = false,
                                            },
                                            order = { "path" },
                                        },
                                    },
                                },
                            },
                            apply = function(c)
                                local Svc = require("cordis").class("WatchSvc", mare.Service)
                                function Svc:constructor(owner)
                                    Svc.super.constructor(self, owner, "watch_svc")
                                end
                                function Svc:watch(path, registration)
                                    assert(path == "src")
                                    assert(type(registration) == "table" and type(registration.id) == "string")
                                    mare._PROBE:push_trace("provider:" .. registration.id)
                                    registration:on_commit(function()
                                        mare._PROBE:push_trace("on_commit:" .. registration.id)
                                    end)
                                    return function()
                                        mare._PROBE:wait_dispose()
                                    end
                                end
                                c:plugin(Svc)
                            end,
                        }"#,
                ),
            };
            let cons_src = crate::PluginSource {
                name_hint: "reg_ctx_cons".into(),
                origin: crate::Origin::Builtin,
                path: None,
                code: Some(
                    br#"return {
                            name = "reg_ctx_cons",
                            provide = { "cons_runner" },
                            inject = { "watch_svc" },
                            contracts = {
                                cons_runner = {
                                    methods = {
                                        run = {
                                            doc = "run watch probe",
                                            expose = "both",
                                            params = { type = "object", additionalProperties = false },
                                            result = { type = "string" },
                                        },
                                    },
                                },
                            },
                            apply = function(c)
                                local Runner = require("cordis").class("ConsRunner", mare.Service)
                                function Runner:constructor(owner)
                                    Runner.super.constructor(self, owner, "cons_runner")
                                end
                                function Runner:run()
                                    local ok_spoof = pcall(function()
                                        return c.watch_svc:watch("src", { id = "spoofed-id" })
                                    end)
                                    assert(not ok_spoof, "caller must not spoof trailing registration_context arg")
                                    local dispose, reg_id = c.watch_svc:watch("src")
                                    assert(type(dispose) == "function" and type(reg_id) == "string" and reg_id ~= "spoofed-id")
                                    mare._PROBE:push_trace("returned:" .. reg_id)
                                    mare._PROBE:save_dispose(dispose)
                                    return reg_id
                                end
                                c:plugin(Runner)
                            end,
                        }"#,
                ),
            };
            let d_prov = k2.load_def(&prov_src).unwrap();
            let d_cons = k2.load_def(&cons_src).unwrap();
            k2.set_defs(vec![d_prov, d_cons]);
            k2.start().await.unwrap();
            assert!(
                k2.problems().iter().all(|p| p.contains("hooks")),
                "unexpected k2 problems: {:?}",
                k2.problems()
            );

            let runner_caller = k2.open_owner("runner_caller", "user").unwrap();
            let out = k2
                .call_service_export(runner_caller, None, "cons_runner", "run", json!({}), CancellationToken::new())
                .await
                .unwrap();
            let reg_id = out.as_str().unwrap().to_owned();
            assert_eq!(
                &*trace2.borrow(),
                &[
                    format!("provider:{reg_id}"),
                    format!("on_commit:{reg_id}"),
                    format!("returned:{reg_id}"),
                ]
            );

            // Concurrent Lua dispose calls synchronize on the kernel mutex: first attempt fails
            // and keeps slot for retry; retry succeeds and runs disposer cleanly once more.
            let dispose_fn = saved_dispose.borrow_mut().take().unwrap();
            let f1 = tokio::task::spawn_local({
                let f = dispose_fn.clone();
                async move { f.call_async::<()>(()).await }
            });
            let f2 = tokio::task::spawn_local({
                let f = dispose_fn.clone();
                async move { f.call_async::<()>(()).await }
            });
            tokio::task::yield_now().await;
            gate2.notify_waiters();
            let (res1, res2) = tokio::join!(f1, f2);
            assert!(res1.unwrap().is_err(), "first failing disposer must raise");
            assert!(res2.unwrap().is_ok(), "serialized second caller must retry retained slot and succeed");
            assert_eq!(disp_runs2.get(), 2);
            // Third call is now a silent idempotent no-op.
            dispose_fn.call_async::<()>(()).await.unwrap();
            assert_eq!(disp_runs2.get(), 2);
        })
        .await;
}

#[tokio::test]
async fn reserve_registration_commit_and_drop_lifecycle() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();
            let caller = k.open_owner("reserve_caller", "user").unwrap();
            let caller_other = k.open_owner("reserve_caller_other", "user").unwrap();

            // 1. Reserving an explicit ID blocks duplicate reservation across both callers,
            // `insert_connection_registration`, and `callback_lifetimes` until dropped.
            let pending_a = k.reserve_registration(caller, Some("custom-id-1".into())).unwrap();
            assert_eq!(pending_a.id(), "custom-id-1");
            let aborted_hook_ran = std::rc::Rc::new(Cell::new(false));
            let committed_hook_ran = std::rc::Rc::new(Cell::new(false));
            let reg_ctx_a = pending_a.registration_context().unwrap();
            let abort_flag = aborted_hook_ran.clone();
            let commit_flag = committed_hook_ran.clone();
            reg_ctx_a
                .get::<Function>("on_abort")
                .unwrap()
                .call::<()>((
                    reg_ctx_a.clone(),
                    mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                        abort_flag.set(true);
                        Ok(())
                    })
                    .unwrap(),
                ))
                .unwrap();
            reg_ctx_a
                .get::<Function>("on_commit")
                .unwrap()
                .call::<()>((
                    reg_ctx_a,
                    mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                        commit_flag.set(true);
                        Ok(())
                    })
                    .unwrap(),
                ))
                .unwrap();
            let token = CancellationToken::new();
            k.st().callback_lifetimes.insert("custom-id-1".into(), token.clone());
            let dup_err = match k.reserve_registration(caller_other, Some("custom-id-1".into())) {
                Ok(_) => panic!("duplicate registration ID across callers must fail"),
                Err(e) => e,
            };
            assert!(matches!(dup_err, ServiceCallError::Arguments(_)), "{dup_err:?}");
            let dup_conn = k
                .insert_connection_registration(
                    caller_other,
                    Some("custom-id-1".into()),
                    Value::Function(mare_shared::lua::reg::test_sync_fn(lua, |_, ()| Ok(())).unwrap()),
                    None,
                )
                .unwrap_err();
            assert!(matches!(dup_conn, ServiceCallError::Arguments(_)), "{dup_conn:?}");

            // Dropping without commit frees the ID reservation, fires on_abort (not on_commit), and cancels callbacks.
            drop(pending_a);
            assert!(token.is_cancelled(), "dropping uncommitted reservation must cancel callbacks");
            assert!(aborted_hook_ran.get(), "on_abort must run on uncommitted drop");
            assert!(!committed_hook_ran.get(), "on_commit must NOT run on uncommitted drop");

            // 2. Re-reserving and committing fires on_commit strictly at commit and activates `release_registration`.
            let pending_b = k.reserve_registration(caller, Some("custom-id-1".into())).unwrap();
            let commit_b = std::rc::Rc::new(Cell::new(false));
            let commit_b_flag = commit_b.clone();
            let reg_ctx_b = pending_b.registration_context().unwrap();
            reg_ctx_b
                .get::<Function>("on_commit")
                .unwrap()
                .call::<()>((
                    reg_ctx_b,
                    mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                        commit_b_flag.set(true);
                        Ok(())
                    })
                    .unwrap(),
                ))
                .unwrap();
            let released = std::rc::Rc::new(Cell::new(0usize));
            let released_fn = released.clone();
            let disposer = mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                released_fn.set(released_fn.get() + 1);
                Ok(())
            })
            .unwrap();
            assert!(!commit_b.get());
            let id = pending_b.commit(Value::Function(disposer)).await.unwrap();
            assert_eq!(id, "custom-id-1");
            assert!(commit_b.get(), "on_commit must fire when commit completes");
            assert_eq!(released.get(), 0);
            assert!(k.release_registration(caller, &id).await.unwrap());
            assert_eq!(released.get(), 1);

            // 3. Committing after caller disposal runs disposer immediately; if disposer fails,
            // retains it in `pending_releases` so `retry_releases` cleans it up once recovered.
            let caller2 = k.open_owner("reserve_caller_disposed", "user").unwrap();
            let pending_c = k.reserve_registration(caller2, None).unwrap();
            let commit_c = std::rc::Rc::new(Cell::new(false));
            let commit_c_flag = commit_c.clone();
            let reg_ctx_c = pending_c.registration_context().unwrap();
            reg_ctx_c
                .get::<Function>("on_commit")
                .unwrap()
                .call::<()>((
                    reg_ctx_c,
                    mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                        commit_c_flag.set(true);
                        Ok(())
                    })
                    .unwrap(),
                ))
                .unwrap();
            let _ = k.dispose_ctx_defer_callbacks(caller2).await;
            let should_fail = std::rc::Rc::new(Cell::new(true));
            let fail_flag = should_fail.clone();
            let disposed_called = std::rc::Rc::new(Cell::new(0usize));
            let disposed_fn = disposed_called.clone();
            let flaky_late_disposer = mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                disposed_fn.set(disposed_fn.get() + 1);
                if fail_flag.get() {
                    return Err(mlua::Error::runtime("temporary cleanup failure"));
                }
                Ok(())
            })
            .unwrap();
            let err = pending_c.commit(Value::Function(flaky_late_disposer)).await.unwrap_err();
            assert!(matches!(err, ServiceCallError::CallerDisposed), "{err:?}");
            assert!(!commit_c.get(), "on_commit must NOT fire after CallerDisposed");
            assert_eq!(disposed_called.get(), 1);
            // Because first release failed, disposer must be retained in pending_releases and retried!
            should_fail.set(false);
            assert_eq!(k.retry_releases().await, 0, "retry_releases must resolve retained late-commit disposer");
            assert_eq!(disposed_called.get(), 2, "retried late-commit disposer must run once recovered");
        })
        .await;
}

#[tokio::test]
async fn late_commit_cancelled_mid_release_retains_disposer_for_retry_releases() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();
            let caller = k.open_owner("late_cancel_caller", "user").unwrap();
            let pending = k.reserve_registration(caller, None).unwrap();
            let _ = k.dispose_ctx_defer_callbacks(caller).await;

            let started = Rc::new(tokio::sync::Notify::new());
            let release_gate = Rc::new(tokio::sync::Notify::new());
            let runs = Rc::new(Cell::new(0usize));
            let started_fn = started.clone();
            let gate_fn = release_gate.clone();
            let runs_fn = runs.clone();
            let async_disposer = mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                let started_fn = started_fn.clone();
                let gate_fn = gate_fn.clone();
                let runs_fn = runs_fn.clone();
                async move {
                    runs_fn.set(runs_fn.get() + 1);
                    if runs_fn.get() == 1 {
                        started_fn.notify_one();
                        gate_fn.notified().await;
                    }
                    Ok(())
                }
            })
            .unwrap();

            let mut completed = false;
            {
                let commit_fut = pending.commit(Value::Function(async_disposer));
                tokio::pin!(commit_fut);
                tokio::select! {
                    _ = &mut commit_fut => {
                        completed = true;
                    }
                    _ = started.notified() => {}
                }
            }
            assert!(!completed, "commit must be cancelled while release_held awaits");
            assert_eq!(runs.get(), 1);
            // Slot must already sit in `pending_releases` and recover cleanly on retry_releases().
            assert_eq!(k.retry_releases().await, 0, "retry_releases must run cancelled late-commit disposer");
            assert_eq!(runs.get(), 2, "cancelled late-commit disposer must run again on retry");
        })
        .await;
}

#[tokio::test]
async fn commit_hook_failure_rolls_back_and_disposes_for_owned_and_local_registrations() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();
            let caller = k.open_owner("commit_hook_fail_caller", "user").unwrap();

            for owner in [Some(caller), None] {
                let pending = k.reserve_registration_optional(owner, None).unwrap();
                let reg_id = pending.id().to_owned();
                let reg_ctx = pending.registration_context().unwrap();
                reg_ctx
                    .get::<Function>("on_commit")
                    .unwrap()
                    .call::<()>((reg_ctx.clone(), mare_shared::lua::reg::test_sync_fn(lua, |_, ()| Ok(())).unwrap()))
                    .unwrap();
                reg_ctx
                    .get::<Function>("on_commit")
                    .unwrap()
                    .call::<()>((
                        reg_ctx,
                        mare_shared::lua::reg::test_sync_fn(lua, |_, ()| {
                            Err::<(), _>(mlua::Error::runtime("boom in commit hook"))
                        })
                        .unwrap(),
                    ))
                    .unwrap();

                let should_fail = Rc::new(Cell::new(true));
                let fail_flag = should_fail.clone();
                let disposed = Rc::new(Cell::new(0usize));
                let disposed_fn = disposed.clone();
                let disposer = mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                    disposed_fn.set(disposed_fn.get() + 1);
                    if fail_flag.get() {
                        return Err(mlua::Error::runtime("rollback cleanup failed"));
                    }
                    Ok(())
                })
                .unwrap();

                let err = pending.commit(Value::Function(disposer)).await.unwrap_err();
                assert!(matches!(err, ServiceCallError::Result(ref m) if m.contains("boom in commit hook")), "{err:?}");
                assert!(k.owner_registrations_matching(caller, "").is_empty());
                assert!(!k.st().local_registrations.contains_key(&reg_id));
                assert_eq!(disposed.get(), 1, "rollback cleanup must execute immediately on hook failure");
                should_fail.set(false);
                assert_eq!(k.retry_releases().await, 0, "failed rollback disposer must recover on retry");
                assert_eq!(disposed.get(), 2);
            }
        })
        .await;
}

#[tokio::test]
async fn reentrant_concurrent_and_cancelled_release_for_owned_and_local_registrations() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();
            let caller = k.open_owner("reentrant_caller", "user").unwrap();

            // 1. Reentrant release inside disposer (A -> release(A)) does not deadlock and executes once.
            for owner in [Some(caller), None] {
                let pending = k.reserve_registration_optional(owner, None).unwrap();
                let reg_id = pending.id().to_owned();
                let runs = Rc::new(Cell::new(0usize));
                let inner_res = Rc::new(Cell::new(None::<bool>));
                let k_inner = k.clone();
                let id_inner = reg_id.clone();
                let runs_fn = runs.clone();
                let inner_res_fn = inner_res.clone();
                let reentrant_disposer = mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                    let k_inner = k_inner.clone();
                    let id_inner = id_inner.clone();
                    let runs_fn = runs_fn.clone();
                    let inner_res_fn = inner_res_fn.clone();
                    async move {
                        runs_fn.set(runs_fn.get() + 1);
                        let nested = k_inner
                            .release_registration_for_lua(owner, &id_inner)
                            .await
                            .map_err(|e| mlua::Error::runtime(e.to_string()))?;
                        inner_res_fn.set(Some(nested));
                        Ok(())
                    }
                })
                .unwrap();
                pending.commit(Value::Function(reentrant_disposer)).await.unwrap();
                assert!(k.release_registration_for_lua(owner, &reg_id).await.unwrap());
                assert_eq!(runs.get(), 1);
                assert_eq!(inner_res.get(), Some(false), "reentrant release must return false cleanly");
                assert!(!k.release_registration_for_lua(owner, &reg_id).await.unwrap());
            }

            // 2. Cancelled mid-release restores Committed state and wakes concurrent waiter cleanly.
            for owner in [Some(caller), None] {
                let pending = k.reserve_registration_optional(owner, None).unwrap();
                let reg_id = pending.id().to_owned();
                let started = Rc::new(tokio::sync::Notify::new());
                let gate = Rc::new(tokio::sync::Notify::new());
                let runs = Rc::new(Cell::new(0usize));
                let started_fn = started.clone();
                let gate_fn = gate.clone();
                let runs_fn = runs.clone();
                let cancellable_disposer = mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                    let started_fn = started_fn.clone();
                    let gate_fn = gate_fn.clone();
                    let runs_fn = runs_fn.clone();
                    async move {
                        let attempt = runs_fn.get() + 1;
                        runs_fn.set(attempt);
                        if attempt == 1 {
                            started_fn.notify_one();
                            gate_fn.notified().await;
                        }
                        Ok(())
                    }
                })
                .unwrap();
                pending.commit(Value::Function(cancellable_disposer)).await.unwrap();

                let k1 = k.clone();
                let id1 = reg_id.clone();
                let mut fut1 = Box::pin(k1.release_registration_for_lua(owner, &id1));
                let mut fut2 = Box::pin(k.release_registration_for_lua(owner, &reg_id));

                // Drive fut1 until disposer starts awaiting `gate`, then register fut2 on `done.notified()`.
                tokio::select! {
                    r = &mut fut1 => panic!("fut1 should remain pending at gate: {r:?}"),
                    _ = started.notified() => {}
                }
                std::future::poll_fn(|cx| {
                    assert!(fut2.as_mut().poll(cx).is_pending(), "concurrent release must await first release");
                    std::task::Poll::Ready(())
                })
                .await;
                assert_eq!(runs.get(), 1);

                // Cancel fut1; ReleaseGuard must restore Committed and wake fut2 to finish releasing!
                drop(fut1);
                assert!(fut2.await.unwrap(), "concurrent waiter must recover and release after first release cancels");
                assert_eq!(runs.get(), 2);
                assert!(!k.release_registration_for_lua(owner, &reg_id).await.unwrap());
            }
        })
        .await;
}

#[tokio::test]
async fn reentrant_retry_releases_inside_pending_disposer_preserves_queue_ownership_on_failure_and_cancel() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();
            let caller = k.open_owner("pending_reentrant_caller", "user").unwrap();

            // 1. Disposer queued via `release_or_queue_registration` calls `retry_releases()`
            // reentrantly and then errors. `pending_releases` must keep the entry until retry succeeds.
            let pending_err = k.reserve_registration_optional(Some(caller), None).unwrap();
            let err_id = pending_err.id().to_owned();
            let err_runs = Rc::new(Cell::new(0usize));
            let reentrant_seen_pending = Rc::new(Cell::new(0usize));
            let k_err = k.clone();
            let err_runs_fn = err_runs.clone();
            let seen_pending_fn = reentrant_seen_pending.clone();
            let failing_reentrant_disposer = mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                let k_err = k_err.clone();
                let err_runs_fn = err_runs_fn.clone();
                let seen_pending_fn = seen_pending_fn.clone();
                async move {
                    let attempt = err_runs_fn.get() + 1;
                    err_runs_fn.set(attempt);
                    let remaining = k_err.retry_releases().await;
                    seen_pending_fn.set(remaining);
                    if attempt == 1 {
                        return Err(mlua::Error::runtime("disposer failed after reentrant retry"));
                    }
                    Ok(())
                }
            })
            .unwrap();
            pending_err.commit(Value::Function(failing_reentrant_disposer)).await.unwrap();

            k.release_or_queue_registration(caller, &err_id).await;
            assert_eq!(err_runs.get(), 1);
            assert_eq!(
                reentrant_seen_pending.get(),
                1,
                "reentrant retry_releases must not prune the actively releasing handle"
            );
            assert_eq!(
                k.st().pending_releases.len(),
                1,
                "failing disposer after reentrant retry_releases must keep pending_releases ownership"
            );
            assert_eq!(k.retry_releases().await, 0);
            assert_eq!(err_runs.get(), 2);

            // 2. Disposer queued via `release_or_queue_registration` calls `retry_releases()`
            // reentrantly and is then cancelled mid-await. `pending_releases` must retain it.
            let pending_cancel = k.reserve_registration_optional(Some(caller), None).unwrap();
            let cancel_id = pending_cancel.id().to_owned();
            let cancel_runs = Rc::new(Cell::new(0usize));
            let cancel_reentrant_seen = Rc::new(Cell::new(0usize));
            let started = Rc::new(tokio::sync::Notify::new());
            let gate = Rc::new(tokio::sync::Notify::new());
            let k_cancel = k.clone();
            let cancel_runs_fn = cancel_runs.clone();
            let cancel_seen_fn = cancel_reentrant_seen.clone();
            let started_fn = started.clone();
            let gate_fn = gate.clone();
            let cancellable_reentrant_disposer = mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                let k_cancel = k_cancel.clone();
                let cancel_runs_fn = cancel_runs_fn.clone();
                let cancel_seen_fn = cancel_seen_fn.clone();
                let started_fn = started_fn.clone();
                let gate_fn = gate_fn.clone();
                async move {
                    let attempt = cancel_runs_fn.get() + 1;
                    cancel_runs_fn.set(attempt);
                    let remaining = k_cancel.retry_releases().await;
                    cancel_seen_fn.set(remaining);
                    if attempt == 1 {
                        started_fn.notify_one();
                        gate_fn.notified().await;
                    }
                    Ok(())
                }
            })
            .unwrap();
            pending_cancel.commit(Value::Function(cancellable_reentrant_disposer)).await.unwrap();

            {
                let release_fut = k.release_or_queue_registration(caller, &cancel_id);
                tokio::pin!(release_fut);
                tokio::select! {
                    _ = &mut release_fut => panic!("release_or_queue_registration must suspend at gate"),
                    _ = started.notified() => {}
                }
            }
            assert_eq!(cancel_runs.get(), 1);
            assert_eq!(
                cancel_reentrant_seen.get(),
                1,
                "reentrant retry_releases must not prune actively releasing slot"
            );
            assert_eq!(
                k.st().pending_releases.len(),
                1,
                "cancelled disposer after reentrant retry_releases must remain queued in pending_releases"
            );
            assert_eq!(k.retry_releases().await, 0);
            assert_eq!(cancel_runs.get(), 2);
        })
        .await;
}

#[tokio::test]
async fn pending_registration_remains_in_pending_releases_until_committed_or_aborted() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();

            // 1. Caller disposed while registration is still `Pending`: `Pending` stays in
            // `pending_releases` across `retry_releases()`, then `commit()` transitions to
            // `Committed` and removes it once released (including retry after first failure).
            let caller1 = k.open_owner("pending_commit_after_dispose", "user").unwrap();
            let pending1 = k.reserve_registration_optional(Some(caller1), None).unwrap();
            k.dispose_ctx(caller1).await;
            assert_eq!(k.st().pending_releases.len(), 1, "pending slot must stay queued on dispose");
            assert_eq!(
                k.retry_releases().await,
                1,
                "ReleaseOutcome::Pending must NOT prune pending_releases prematurely"
            );

            let runs = Rc::new(Cell::new(0usize));
            let runs_fn = runs.clone();
            let fail_once_disposer = mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                let runs_fn = runs_fn.clone();
                async move {
                    let attempt = runs_fn.get() + 1;
                    runs_fn.set(attempt);
                    if attempt == 1 {
                        return Err(mlua::Error::runtime("transient late dispose error"));
                    }
                    Ok(())
                }
            })
            .unwrap();
            let commit_err = pending1.commit(Value::Function(fail_once_disposer)).await;
            assert!(matches!(commit_err, Err(ServiceCallError::CallerDisposed)), "{commit_err:?}");
            assert_eq!(runs.get(), 1);
            assert_eq!(
                k.st().pending_releases.len(),
                1,
                "failed late commit dispose must keep a single pending_releases entry without duplicating"
            );
            assert_eq!(k.retry_releases().await, 0);
            assert_eq!(runs.get(), 2);

            // 2. Caller disposed while registration is `Pending`, then `PendingRegistration`
            // drops (aborts before commit): `Drop` runs `on_abort`, transitions slot phase to
            // `Released`, and prunes the aborted slot from `pending_releases`.
            let caller2 = k.open_owner("pending_abort_after_dispose", "user").unwrap();
            let pending2 = k.reserve_registration_optional(Some(caller2), None).unwrap();
            let reg_ctx2 = pending2.registration_context().unwrap();
            let aborted = Rc::new(Cell::new(false));
            let aborted_fn = aborted.clone();
            let on_abort_fn: Function = reg_ctx2.get("on_abort").unwrap();
            let hook = mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                aborted_fn.set(true);
                Ok(Value::Nil)
            })
            .unwrap();
            on_abort_fn.call::<()>((reg_ctx2, hook)).unwrap();

            k.dispose_ctx(caller2).await;
            assert_eq!(k.st().pending_releases.len(), 1);
            assert_eq!(k.retry_releases().await, 1);

            let slot_ref = Rc::clone(&pending2.slot);
            drop(pending2);
            assert!(aborted.get(), "PendingRegistration::drop must fire on_abort");
            assert!(matches!(slot_ref.borrow().phase, RegistrationPhase::Released));
            assert_eq!(
                k.st().pending_releases.len(),
                0,
                "aborted pending slot must not remain stuck in pending_releases"
            );
            assert_eq!(k.retry_releases().await, 0);
        })
        .await;
}
