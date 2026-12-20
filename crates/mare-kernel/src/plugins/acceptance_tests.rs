//! Real Rust `mlua`/Tokio host acceptance coverage for `cordis-lua` v1.0.2 and `mare-kernel`
//! lifecycle invariants (`#747`):
//! - `getImpl` lookup paths in `calls.refuse_taken` and `kernel:provides`
//! - `C-12` filtered `emit` / `bail` listener removal
//! - `C-13` `PENDING` fiber rejecting `_resolve` / config validation
//! - `C-14` throwing `internal/replace` observer
//! - `C-15` circular log data & `:leak(clean)`
//! - `M-2` overlapping reload / `internal/update` gate ordering
//! - Group stop / row deletion (`loader:await()` waiting for gated entry cleanup)
//! - Real `mlua`/Tokio `/reload` cancellation, RPC disconnect while cleanup is in progress,
//!   clean shutdown, and external cancellation of a coroutine suspended on a native latch.

use std::time::{Duration, Instant};

use mlua::{Function, Lua, MultiValue, Table, UserDataRef};
use tokio_util::sync::CancellationToken;

use crate::{Kernel, Origin, PluginSource};

fn install_real_mare_task(lua: &Lua) -> mlua::Result<()> {
    mare_shared::lua::register_task_userdata(lua)?;
    let mare = lua.create_table()?;
    let task = lua.create_table()?;
    let t0 = Instant::now();

    task.set(
        "spawn",
        mare_shared::lua::reg::test_sync_fn(lua, |lua, (f, args): (Function, MultiValue)| {
            mare_shared::lua::TaskHandle::spawn(lua, f, args)
        })?,
    )?;
    task.set(
        "sleep",
        mare_shared::lua::reg::test_async_fn(
            lua,
            |_, (ms, tok): (f64, Option<UserDataRef<mare_shared::lua::Token>>)| {
                let tok = tok.map(|t| t.0.clone());
                async move {
                    let dur = Duration::from_millis(ms.max(0.0) as u64);
                    match tok {
                        Some(t) => Ok(tokio::select! {
                            biased;
                            _ = t.cancelled() => false,
                            _ = tokio::time::sleep(dur) => true,
                        }),
                        None => {
                            tokio::time::sleep(dur).await;
                            Ok(true)
                        }
                    }
                }
            },
        )?,
    )?;
    task.set(
        "token",
        mare_shared::lua::reg::test_sync_fn(lua, |_, ()| Ok(mare_shared::lua::Token(CancellationToken::new())))?,
    )?;
    task.set("clock", mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| Ok(t0.elapsed().as_secs_f64() * 1000.0))?)?;

    mare.set("task", task)?;
    lua.globals().set("mare", mare.clone())?;
    Ok(())
}

fn kernel_with_real_host() -> Kernel {
    let lua = Lua::new();
    install_real_mare_task(&lua).unwrap();
    let k = Kernel::new(lua, serde_json::json!({})).unwrap();
    k.expose_test_boot();
    k
}

fn register_memory_plugin(k: &Kernel, name: &str, code: &'static str) {
    let src =
        PluginSource { name_hint: name.to_string(), origin: Origin::User, path: None, code: Some(code.as_bytes()) };
    let def = k.load_def(&src).unwrap();
    k.st().defs.push(def);
}

fn install_contracts_lua(k: &Kernel, lua_expr: &str) {
    let tbl: Table = k.lua().load(lua_expr).eval().unwrap();
    k.install_service_contracts(tbl).unwrap();
}

async fn eval_async<R: mlua::FromLuaMulti>(k: &Kernel, chunk: &str) -> R {
    let f: Function = k.lua().load(chunk).into_function().unwrap();
    mare_shared::lua::call_async(k.lua(), &f, ()).await.unwrap()
}

async fn run_local_bounded<F>(name: &str, fut: F)
where
    F: std::future::Future<Output = ()>,
{
    tokio::time::timeout(Duration::from_secs(15), tokio::task::LocalSet::new().run_until(fut))
        .await
        .unwrap_or_else(|_| panic!("acceptance test `{name}` timed out after 15s"));
}

#[tokio::test]
async fn getimpl_lookup_paths_refuse_taken_and_kernel_provides() {
    run_local_bounded("getimpl_lookup_paths_refuse_taken_and_kernel_provides", async {
        let k = kernel_with_real_host();
        install_contracts_lua(
            &k,
            r#"return {
                    kernel = {
                        methods = {
                            provides = {
                                doc = "whether the caller's fiber provides name",
                                expose = "lua",
                                provider = "host",
                                params = {
                                    type = "object",
                                    properties = { name = { type = "string" } },
                                    required = { "name" },
                                    additionalProperties = false,
                                },
                                order = { "name" },
                                result = { type = "boolean" },
                            },
                        },
                    },
                    slot_svc = {
                        methods = {
                            who = {
                                doc = "who",
                                expose = "lua",
                                params = { type = "object", properties = {}, additionalProperties = false },
                                order = {},
                                result = { type = "string" },
                            },
                        },
                    },
                    other_slot_svc = {
                        methods = {},
                    },
                }"#,
        );

        register_memory_plugin(
            &k,
            "first_prov",
            r#"return {
                    name = "first_prov",
                    provide = { "slot_svc" },
                    apply = function(ctx)
                        local cordis = require("cordis")
                        local Svc = cordis.class("SlotSvc", mare.Service)
                        function Svc:constructor(c, tag)
                            self.tag = tag
                            Svc.super.constructor(self, c, "slot_svc")
                        end
                        function Svc:who()
                            return self.tag
                        end

                        Svc.new(ctx, "first")
                        mare._loading_owns_slot = ctx:get("kernel"):provides("slot_svc")
                        mare._loading_child_owns_slot = ctx:extend():get("kernel"):provides("slot_svc")
                        mare._loading_missing_slot = ctx:get("kernel"):provides("no_such_svc")

                        local ok, err = pcall(Svc.new, ctx, "dup-same-fiber")
                        mare._dup_same_code = (not ok and type(err) == "table") and err.code or tostring(err)

                        mare._first_ctx = ctx
                        mare._gate = mare.task.token()
                        mare._entered_first:cancel()
                        mare._gate:wait()
                    end,
                }"#,
        );
        register_memory_plugin(
            &k,
            "second_prov",
            r#"return {
                    name = "second_prov",
                    provide = { "other_slot_svc" },
                    apply = function(ctx)
                        local ok_body, body_err = pcall(function()
                            local cordis = require("cordis")
                            local Svc = cordis.class("SlotSvc2", mare.Service)
                            function Svc:constructor(c, tag)
                                self.tag = tag
                                Svc.super.constructor(self, c, "slot_svc")
                            end
                            function Svc:who()
                                return self.tag
                            end

                            -- While first_prov is still LOADING (strict=false check in refuse_taken & kernel:provides):
                            mare._other_loading_provides = ctx:get("kernel"):provides("slot_svc")
                            local ok, err = pcall(Svc.new, ctx, "dup-other-fiber")
                            mare._dup_other_code = (not ok and type(err) == "table") and err.code or tostring(err)

                            -- Isolated slot does not see outer `slot_svc`, and an isolated `plain_iso` slot is visible
                            -- via `getImpl(name, false)` (`kernel:provides` & `get(..., false)`) only inside `iso2`.
                            local iso = ctx:isolate("slot_svc")
                            mare._iso_ctx = iso
                            mare._iso_provides_slot = iso:get("kernel"):provides("slot_svc")

                            local iso2 = ctx:isolate("plain_iso")
                            iso2:provide("plain_iso", {
                                who = function()
                                    return "isolated"
                                end,
                            })
                            mare._iso_who = iso2:get("plain_iso", false):who()
                            mare._iso_provides_plain = iso2:get("kernel"):provides("plain_iso")
                            mare._outer_provides_plain = ctx:get("kernel"):provides("plain_iso")
                            mare._second_ctx = ctx
                        end)
                        if not ok_body then
                            mare._s2_err = tostring(body_err)
                        end
                        mare._entered_second:cancel()
                    end,
                }"#,
        );

        k.lua()
            .load("mare._entered_first = mare.task.token(); mare._entered_second = mare.task.token()")
            .exec()
            .unwrap();
        let k_start = k.clone();
        let start_task = tokio::task::spawn_local(async move { k_start.start().await });

        // Wait until first_prov paused inside apply (while LOADING) and second_prov also ran.
        let wait_fut = eval_async::<()>(
            &k,
            r#"
                mare._entered_first:wait()
                mare._entered_second:wait()
                "#,
        );
        if tokio::time::timeout(Duration::from_secs(3), wait_fut).await.is_err() {
            let probs = k.problems();
            let (first_set, s2_err, second_set): (bool, Option<String>, bool) = k
                .lua()
                .load("return mare._first_ctx ~= nil, mare._s2_err, mare._second_ctx ~= nil")
                .eval()
                .unwrap();
            let finished = start_task.is_finished();
            panic!(
                "did not enter both providers within 3s: first_set={first_set}, s2_err={s2_err:?}, second_set={second_set}, start_finished={finished}, problems={probs:?}"
            );
        }
        let s2_err: Option<String> = k.lua().load("return mare._s2_err").eval().unwrap();
        assert!(s2_err.is_none(), "second_prov failed: {s2_err:?}");

        let (loading_owns, loading_child_owns, loading_missing, dup_same, other_loading_provides, dup_other): (
            bool,
            bool,
            bool,
            String,
            bool,
            String,
        ) = eval_async(
            &k,
            r#"
                return mare._loading_owns_slot,
                    mare._loading_child_owns_slot,
                    mare._loading_missing_slot,
                    mare._dup_same_code,
                    mare._other_loading_provides,
                    mare._dup_other_code
                "#,
        )
        .await;
        let (iso_provides_slot, iso_who, iso_provides_plain, outer_provides_plain): (bool, String, bool, bool) =
            eval_async(
                &k,
                r#"
                return mare._iso_provides_slot,
                    mare._iso_who,
                    mare._iso_provides_plain,
                    mare._outer_provides_plain
                "#,
            )
            .await;
        let (refuse_first_code, refuse_second_code, refuse_iso_ok): (String, String, bool) = eval_async(
            &k,
            r#"
                local calls = require("mare_kernel.calls")
                local ok1, err1 = pcall(calls.refuse_taken, mare._first_ctx, "slot_svc", 1)
                local ok2, err2 = pcall(calls.refuse_taken, mare._second_ctx, "slot_svc", 1)
                local ok3 = pcall(calls.refuse_taken, mare._iso_ctx, "slot_svc", 1)
                return (not ok1 and type(err1) == "table") and err1.code or tostring(err1),
                    (not ok2 and type(err2) == "table") and err2.code or tostring(err2),
                    ok3
                "#,
        )
        .await;

        assert!(loading_owns, "kernel:provides must see LOADING provision via getImpl(name, false)");
        assert!(loading_child_owns, "child context inherits owning fiber identity");
        assert!(!loading_missing);
        assert_eq!(dup_same, "already_provided");
        assert!(!other_loading_provides, "another fiber must report false for kernel:provides");
        assert_eq!(dup_other, "already_provided");
        assert!(!iso_provides_slot, "isolated context must hide outer slot_svc");
        assert_eq!(iso_who, "isolated");
        assert!(iso_provides_plain);
        assert!(!outer_provides_plain);
        assert_eq!(refuse_first_code, "already_provided");
        assert_eq!(refuse_second_code, "already_provided");
        assert!(refuse_iso_ok, "calls.refuse_taken must allow isolated slot");

        // Release gate so start() finishes and first_prov reaches ACTIVE.
        eval_async::<()>(&k, "mare._gate:cancel()").await;
        start_task.await.unwrap().unwrap();

        let (active_first, active_second, active_root): (bool, bool, bool) = eval_async(
            &k,
            r#"
                local root = require("mare_kernel.test").boot().root
                return mare._first_ctx:get("kernel"):provides("slot_svc"),
                    mare._second_ctx:get("kernel"):provides("slot_svc"),
                    root:get("kernel"):provides("slot_svc")
                "#,
        )
        .await;
        assert!(active_first);
        assert!(!active_second);
        assert!(!active_root);

        // Dispose first_prov via loader:remove_rows -> first_prov ctx sees inactive_ctx on registration methods,
        // slot_svc is gone from reflect:getImpl, and refuse_taken permits slot_svc again.
        let (first_inactive_code, root_after_remove, second_after_remove, refuse_after_remove): (
            String,
            bool,
            bool,
            bool,
        ) = eval_async(
            &k,
            r#"
                local booted = require("mare_kernel.test").boot()
                local calls = require("mare_kernel.calls")
                booted.loader():remove_rows({ "first_prov" }):await()
                local ok_gone, err_gone = pcall(function()
                    return mare._first_ctx:get("kernel"):provides("slot_svc")
                end)
                return (not ok_gone and type(err_gone) == "table") and err_gone.code or tostring(err_gone),
                    booted.root:get("kernel"):provides("slot_svc"),
                    mare._second_ctx:get("kernel"):provides("slot_svc"),
                    pcall(calls.refuse_taken, mare._second_ctx, "slot_svc", 1)
                "#,
        )
        .await;
        assert_eq!(first_inactive_code, "inactive_ctx");
        assert!(!root_after_remove);
        assert!(!second_after_remove);
        assert!(refuse_after_remove);

        k.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn c12_filtered_emit_and_bail_listener_removal() {
    run_local_bounded("c12_filtered_emit_and_bail_listener_removal", async {
        let k = kernel_with_real_host();
        install_contracts_lua(
            &k,
            r#"return {
                    c12 = {
                        methods = {},
                        events = {
                            ev = { doc = "c12 emit test event", mode = "emit", expose = "lua" },
                            bail = { doc = "c12 bail test event", mode = "bail", expose = "lua" },
                        },
                    },
                }"#,
        );
        k.start().await.unwrap();

        let (emit_out, bail_res, bail_out): (String, String, String) = eval_async(
            &k,
            r#"
                local booted = require("mare_kernel.test").boot()
                local cordis, root = booted.cordis, booted.root
                local S = cordis.symbols

                local function run_mode(mode, ev_name)
                    local calls = {}
                    local c1 = root:extend({ tag = 1 })
                    local c2 = root:extend({ tag = 2 })
                    local c3 = root:extend({ tag = 3 })
                    local off1, off2, off3
                    off1 = c1:on(ev_name, function()
                        calls[#calls + 1] = 1
                    end)
                    off2 = c2:on(ev_name, function()
                        calls[#calls + 1] = 2
                    end)
                    off3 = c3:on(ev_name, function()
                        calls[#calls + 1] = 3
                        return "hit-3"
                    end)

                    local thisArg = cordis.proto.create(root)
                    thisArg[S.filter] = function(_, target)
                        if target.tag == 1 then
                            off2()
                            return true
                        end
                        return target.tag == 3
                    end

                    local res
                    if mode == "emit" then
                        root:emit(thisArg, ev_name)
                    else
                        res = root:bail(thisArg, ev_name)
                    end
                    off1()
                    off2()
                    off3()
                    return table.concat(calls, ","), res
                end

                local emit_calls = run_mode("emit", "c12/ev")
                local bail_calls, bail_val = run_mode("bail", "c12/bail")
                return emit_calls, tostring(bail_val), bail_calls
                "#,
        )
        .await;

        assert_eq!(emit_out, "1,3");
        assert_eq!(bail_res, "hit-3");
        assert_eq!(bail_out, "1,3");
        k.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn c13_pending_fiber_rejects_invalid_resolve_and_recovers() {
    run_local_bounded("c13_pending_fiber_rejects_invalid_resolve_and_recovers", async {
        let k = kernel_with_real_host();
        k.start().await.unwrap();

        let (ok_bad, err_bad, cfg_after_bad, state_after_bad, state_final, cfg_final, seen): (
            bool,
            String,
            i64,
            String,
            String,
            i64,
            i64,
        ) = eval_async(
            &k,
            r#"
                local booted = require("mare_kernel.test").boot()
                local cordis, root = booted.cordis, booted.root
                local FS = cordis.FiberState
                local nameOf = {}
                for k, v in pairs(FS) do nameOf[v] = k end

                local seen_n = 0
                local f = root:use({
                    inject = { "c13_dep" },
                    apply = function(_, cfg)
                        seen_n = cfg.n
                    end,
                }, { n = 1 }, {
                    config = function(_, cfg, resolve)
                        if cfg.n <= 0 then
                            error(cordis.Error.new("invalid n <= 0"), 0)
                        end
                        return resolve(cfg)
                    end,
                })
                cordis.tick(booted.host)
                assert(f.state == FS.PENDING, "expected PENDING, got " .. tostring(nameOf[f.state]))

                local ok_bad, err_bad = pcall(function()
                    return f:update({ n = 0 })
                end)
                local cfg_after_bad = f.config.n
                local state_after_bad = nameOf[f.state]

                f:update({ n = 2 }):await()
                local dispose_dep = root:provide("c13_dep", { ok = true })
                cordis.await(f)
                local state_final = nameOf[f.state]
                local cfg_final = f.config.n
                dispose_dep()
                cordis.await(f:dispose())
                return ok_bad, tostring(err_bad), cfg_after_bad, state_after_bad, state_final, cfg_final, seen_n
                "#,
        )
        .await;

        assert!(!ok_bad, "PENDING fiber must reject invalid _resolve config update");
        assert!(err_bad.contains("invalid n <= 0"), "{err_bad}");
        assert_eq!(cfg_after_bad, 1, "rejected update must keep previous config");
        assert_eq!(state_after_bad, "PENDING");
        assert_eq!(state_final, "ACTIVE");
        assert_eq!(cfg_final, 2);
        assert_eq!(seen, 2);
        k.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn c14_throwing_internal_replace_observer_keeps_runtime_consistent() {
    run_local_bounded("c14_throwing_internal_replace_observer_keeps_runtime_consistent", async {
        let k = kernel_with_real_host();
        k.start().await.unwrap();

        let (
            ok_direct,
            err_direct,
            cb_is_new,
            cb_not_old,
            active_n,
            has_new,
            alias_same,
            ok_loader,
            err_loader,
            loader_state,
            loader_cb_is_v1,
            loader_n,
        ): (bool, String, bool, bool, i64, bool, bool, bool, String, String, bool, i64) = eval_async(
            &k,
            r#"
                local booted = require("mare_kernel.test").boot()
                local cordis, root = booted.cordis, booted.root

                -- Part 1: direct registry:replace with throwing internal/replace observer
                local current_n = 0
                local old_comp = {
                    name = "c14-old",
                    apply = function()
                        current_n = 1
                    end,
                }
                local new_comp = {
                    name = "c14-new",
                    apply = function()
                        current_n = 2
                    end,
                }
                local fiber = cordis.await(root:use(old_comp))
                assert(current_n == 1)

                local off = root:on("internal/replace", function(f)
                    if rawequal(f, fiber) then
                        error(cordis.Error.new("replace-observer-boom"), 0)
                    end
                end)
                local ok_direct, err_direct = pcall(function()
                    root.registry:replace(old_comp, new_comp)
                end)
                off()
                cordis.await(fiber:await())
                local cb_is_new = rawequal(fiber.runtime.callback, new_comp.apply)
                local cb_not_old = not rawequal(fiber.runtime.callback, old_comp.apply)
                local active_n = current_n
                local has_new = root.registry:has(new_comp)
                local alias_same = rawequal(root.registry:get(old_comp), root.registry:get(new_comp))
                cordis.await(fiber:dispose())

                -- Part 2: MareLoader:replace with throwing internal/replace observer rolls back cleanly to v1
                local loader_n = 0
                local v1 = {
                    name = "c14_row",
                    apply = function()
                        loader_n = 10
                    end,
                }
                local v2 = {
                    name = "c14_row",
                    apply = function()
                        loader_n = 20
                    end,
                }
                local l = booted.loader()
                local orig_import = l.internal.import
                l.internal.import = function(_, name)
                    if name == "c14_row" then
                        return v1
                    end
                    return orig_import(_, name)
                end
                l:apply_rows({ { id = "c14_row", name = "c14_row", config = {} } }):await()
                assert(loader_n == 10)

                local row_fiber = l:fiber("c14_row")
                local throw_once = true
                local off2 = root:on("internal/replace", function(f)
                    if throw_once and rawequal(f, row_fiber) then
                        throw_once = false
                        error(cordis.Error.new("loader-replace-boom"), 0)
                    end
                end)
                local ok_loader, err_loader = pcall(function()
                    l:replace("c14_row", v2):await()
                end)
                off2()
                local row_state = l:row_state("c14_row")
                local loader_cb_is_v1 = rawequal(l:fiber("c14_row").runtime.callback, v1.apply)
                l:remove_rows({ "c14_row" }):await()
                l.internal.import = orig_import

                return ok_direct,
                    tostring(err_direct),
                    cb_is_new,
                    cb_not_old,
                    active_n,
                    has_new,
                    alias_same,
                    ok_loader,
                    tostring(err_loader),
                    tostring(row_state and row_state.state),
                    loader_cb_is_v1,
                    loader_n
                "#,
        )
        .await;

        assert!(!ok_direct);
        assert!(err_direct.contains("replace-observer-boom"), "{err_direct}");
        assert!(cb_is_new, "runtime.callback updated to new_comp.apply");
        assert!(cb_not_old, "runtime.callback must no longer be old_comp.apply");
        assert_eq!(active_n, 2, "new_comp must actually run rather than leaving old apply active");
        assert!(has_new);
        assert!(alias_same, "old_comp alias must resolve to new_comp runtime");
        assert!(!ok_loader);
        assert!(err_loader.contains("loader-replace-boom"), "{err_loader}");
        assert_eq!(loader_state, "ACTIVE");
        assert!(loader_cb_is_v1, "loader:replace rollback must restore v1.apply callback");
        assert_eq!(loader_n, 10, "loader:replace rollback must re-apply v1");
        k.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn c15_circular_log_data_and_leak_clean() {
    run_local_bounded("c15_circular_log_data_and_leak_clean", async {
        let k = kernel_with_real_host();
        k.start().await.unwrap();

        let (formatted, leak_first, leak_second, cleaned_after_src, cleaned_after_tgt): (String, bool, bool, i64, i64) =
            eval_async(
                &k,
                r#"
                local booted = require("mare_kernel.test").boot()
                local cordis, root = booted.cordis, booted.root

                local t = { name = "cycle" }
                t.self = t
                local formatted = cordis.Logger.format({}, { name = "c15", args = { "data=%o", t } })
                -- Also exercise boot.lua's registered exporter without throwing on circular data.
                root.logger:warn("data=%o", t)

                local cleaned = 0
                local function clean()
                    cleaned = cleaned + 1
                end
                local source = cordis.await(root:use(function()
                    return clean
                end))
                local target = cordis.await(root:use(function() end))

                local leak_first = source:leak(clean)
                local leak_second = source:leak(clean)
                target.ctx:effect(function()
                    return clean
                end)

                cordis.await(source:dispose())
                local after_src = cleaned
                cordis.await(target:dispose())
                local after_tgt = cleaned

                return formatted, leak_first, leak_second, after_src, after_tgt
                "#,
            )
            .await;

        assert!(formatted.contains("cycle"), "{formatted}");
        assert!(formatted.contains("[Circular]"), "{formatted}");
        assert!(leak_first, "source:leak(clean) must remove plain disposer");
        assert!(!leak_second, "second source:leak(clean) must return false");
        assert_eq!(cleaned_after_src, 0);
        assert_eq!(cleaned_after_tgt, 1);
        k.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn m2_overlapping_reload_and_internal_update_gate_ordering() {
    run_local_bounded("m2_overlapping_reload_and_internal_update_gate_ordering", async {
        let k = kernel_with_real_host();
        register_memory_plugin(
            &k,
            "m2_plug",
            r#"return {
                    name = "m2_plug",
                    apply = function(ctx, cfg)
                        mare._m2_applied = mare._m2_applied or {}
                        mare._m2_applied[#mare._m2_applied + 1] = cfg.n
                        ctx:on("internal/update", function(_, next_cfg)
                            mare._m2_updates = mare._m2_updates or {}
                            mare._m2_updates[#mare._m2_updates + 1] = next_cfg.n
                            if next_cfg.n == 1 then
                                mare._m2_entered_1:cancel()
                                mare._m2_gate_1:wait()
                            end
                        end)
                    end,
                }"#,
        );
        k.lua().load("mare._m2_entered_1 = mare.task.token(); mare._m2_gate_1 = mare.task.token()").exec().unwrap();
        k.start().await.unwrap();

        let (while_paused_n, while_paused_updates, final_n, final_updates): (i64, String, i64, String) = eval_async(
            &k,
            r#"
                local booted = require("mare_kernel.test").boot()
                local loader = booted.loader()
                local function rows(n)
                    return { { id = "m2_plug", name = "m2_plug", config = { n = n }, origin = "user" } }
                end

                local f1 = loader:apply_rows(rows(1))
                mare._m2_entered_1:wait()
                local fiber = loader:fiber("m2_plug")

                -- Overlapping apply_rows(rows(2)) while internal/update for n=1 is paused at the gate:
                -- fiber.config.n must stay 1 until update 1 releases!
                local f2 = loader:apply_rows(rows(2))
                booted.cordis.tick(booted.host)
                local while_paused_n = fiber.config.n
                local while_paused_updates = table.concat(mare._m2_updates or {}, ",")

                mare._m2_gate_1:cancel()
                f1:await()
                f2:await()

                return while_paused_n,
                    while_paused_updates,
                    fiber.config.n,
                    table.concat(mare._m2_updates or {}, ",")
                "#,
        )
        .await;

        assert_eq!(while_paused_n, 1, "overlapping apply_rows must not overwrite fiber.config early");
        assert_eq!(while_paused_updates, "1");
        assert_eq!(final_n, 2);
        assert_eq!(final_updates, "1,2");
        k.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn group_stop_and_row_deletion_loader_await_waits_for_gated_cleanup() {
    run_local_bounded("group_stop_and_row_deletion_loader_await_waits_for_gated_cleanup", async {
        let k = kernel_with_real_host();
        k.start().await.unwrap();

        let (
            del_settled_early,
            del_cleaned_early,
            del_settled_final,
            del_cleaned_final,
            grp_settled_early,
            grp_cleaned_early,
            grp_settled_final,
            grp_cleaned_final,
        ): (bool, bool, bool, bool, bool, bool, bool, bool) = eval_async(
            &k,
            r#"
                local booted = require("mare_kernel.test").boot()
                local cordis, host = booted.cordis, booted.host
                local L = require("cordis.loader")
                local loader = booted.loader()

                local row_gate = mare.task.token()
                local grp_gate = mare.task.token()
                local row_cleaned = false
                local grp_cleaned = false

                local orig_import = loader.internal.import
                loader.internal.import = function(_, name)
                    if name == "gated_row" then
                        return {
                            name = "gated_row",
                            apply = function(ctx)
                                ctx:effect(function()
                                    return function()
                                        row_gate:wait()
                                        row_cleaned = true
                                    end
                                end, "gated-row-cleanup")
                            end,
                        }
                    elseif name == "gated_child" then
                        return {
                            name = "gated_child",
                            apply = function(ctx)
                                ctx:effect(function()
                                    return function()
                                        grp_gate:wait()
                                        grp_cleaned = true
                                    end
                                end, "gated-child-cleanup")
                            end,
                        }
                    elseif name == "@cordisjs/group" then
                        return L.Group
                    end
                    return orig_import(_, name)
                end

                -- Part 1: row deletion waits in loader:await() until gated entry cleanup finishes.
                loader.root:update({ { id = "gated_row", name = "gated_row", config = {} } }):await()
                loader:await():await()
                loader.root:remove("gated_row")

                local row_settled = false
                local row_wait = loader:await():next(function()
                    row_settled = true
                end)
                cordis.tick(host)
                mare.task.sleep(10)
                local del_settled_early, del_cleaned_early = row_settled, row_cleaned

                row_gate:cancel()
                row_wait:await()
                local del_settled_final, del_cleaned_final = row_settled, row_cleaned

                -- Part 2: group stop waits in loader:await() until gated child cleanup finishes.
                loader.root:create({
                    id = "grp",
                    name = "@cordisjs/group",
                    group = true,
                    config = { { id = "child", name = "gated_child", config = {} } },
                }):await()
                loader:await():await()
                loader.root:remove("grp")

                local grp_settled = false
                local grp_wait = loader:await():next(function()
                    grp_settled = true
                end)
                cordis.tick(host)
                mare.task.sleep(10)
                local grp_settled_early, grp_cleaned_early = grp_settled, grp_cleaned

                grp_gate:cancel()
                grp_wait:await()
                local grp_settled_final, grp_cleaned_final = grp_settled, grp_cleaned

                loader.internal.import = orig_import
                return del_settled_early,
                    del_cleaned_early,
                    del_settled_final,
                    del_cleaned_final,
                    grp_settled_early,
                    grp_cleaned_early,
                    grp_settled_final,
                    grp_cleaned_final
                "#,
        )
        .await;

        assert!(!del_settled_early && !del_cleaned_early);
        assert!(del_settled_final && del_cleaned_final);
        assert!(!grp_settled_early && !grp_cleaned_early);
        assert!(grp_settled_final && grp_cleaned_final);
        k.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn real_host_reload_cancellation_and_recovery_and_clean_shutdown() {
    run_local_bounded("real_host_reload_cancellation_and_recovery_and_clean_shutdown", async {
        // Case 1: drop /reload mid-flight while new apply is suspended on a native latch,
        // then shut down via shutdown_until (Cordis fiber._cancelApply cancels the LOADING task).
        let k1 = kernel_with_real_host();
        register_memory_plugin(
            &k1,
            "cancellable_reload",
            r#"return {
                    name = "cancellable_reload",
                    apply = function(ctx)
                        mare._rel_gen = (mare._rel_gen or 0) + 1
                        local gen = mare._rel_gen
                        local closed_clean = false
                        local _guard <close> = setmetatable({}, {
                            __close = function()
                                closed_clean = true
                                mare._rel_closed = mare._rel_closed or {}
                                mare._rel_closed[gen] = true
                            end,
                        })
                        if gen == 2 then
                            mare._rel_entered_2:cancel()
                            mare._rel_gate_2:wait()
                        end
                        ctx:effect(function()
                            return function()
                                mare._rel_disposed = (mare._rel_disposed or 0) + 1
                            end
                        end)
                        local _ = closed_clean
                    end,
                }"#,
        );
        k1.lua().load("mare._rel_entered_2 = mare.task.token(); mare._rel_gate_2 = mare.task.token()").exec().unwrap();
        k1.start().await.unwrap();

        let k1_rel = k1.clone();
        let mut reload_task = tokio::task::spawn_local(async move { k1_rel.reload(Some("cancellable_reload")).await });

        eval_async::<()>(&k1, "mare._rel_entered_2:wait()").await;
        assert!(k1.is_reloading());
        assert!(k1.reload_incomplete().contains(&"cancellable_reload".to_string()));

        // External Tokio abort of the /reload driver future mid-flight.
        reload_task.abort();
        let _ = (&mut reload_task).await;

        // Reload barrier & KeymapReloadGuard release cleanly, while reload_incomplete preserves target.
        assert!(!k1.is_reloading(), "reloading barrier must clear after reload abort");
        assert!(k1.reload_incomplete().contains(&"cancellable_reload".to_string()));

        // Shutdown cancels the still-LOADING fiber cleanly via fiber._cancelApply without waiting on gate_2!
        let unconfirmed = k1.shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2)).await;
        assert!(unconfirmed.is_empty(), "shutdown must cancel LOADING apply cleanly: {unconfirmed:?}");
        let closed_gen2: bool =
            k1.lua().load("return mare._rel_closed and mare._rel_closed[2] == true").eval().unwrap();
        assert!(closed_gen2, "aborted apply's <close> guard must run during shutdown");

        // Case 2: cancelled reload followed by latch release + retry clears reload_incomplete and finishes cleanly.
        let k2 = kernel_with_real_host();
        register_memory_plugin(
            &k2,
            "retry_reload",
            r#"return {
                    name = "retry_reload",
                    apply = function()
                        mare._r2_gen = (mare._r2_gen or 0) + 1
                        if mare._r2_gen == 2 then
                            mare._r2_entered:cancel()
                            mare._r2_gate:wait()
                        end
                    end,
                }"#,
        );
        k2.lua().load("mare._r2_entered = mare.task.token(); mare._r2_gate = mare.task.token()").exec().unwrap();
        k2.start().await.unwrap();

        let k2_rel = k2.clone();
        let reload2 = tokio::task::spawn_local(async move { k2_rel.reload(Some("retry_reload")).await });
        eval_async::<()>(&k2, "mare._r2_entered:wait()").await;
        reload2.abort();
        let _ = reload2.await;
        assert!(k2.reload_incomplete().contains(&"retry_reload".to_string()));

        eval_async::<()>(&k2, "mare._r2_gate:cancel()").await;
        let report = k2.reload_report(Some("retry_reload")).await.unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(k2.reload_incomplete().is_empty(), "retry reload must clear incomplete set");
        let unconfirmed2 = k2.shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2)).await;
        assert!(unconfirmed2.is_empty(), "{unconfirmed2:?}");
    })
    .await;
}

#[tokio::test]
async fn real_host_rpc_disconnect_while_cleanup_in_progress() {
    run_local_bounded("real_host_rpc_disconnect_while_cleanup_in_progress", async {
        let k = kernel_with_real_host();
        k.start().await.unwrap();

        let (first_wait_ok, second_wait_ok, repeat_nil, third_wait_ok, states_ok): (bool, bool, bool, bool, bool) =
            eval_async(
                &k,
                r#"
                    local booted = require("mare_kernel.test").boot()
                    local cordis = booted.cordis
                    local rpc = booted.service("rpc")

                    -- Subcase A: rpc:disconnect("a") called concurrently by two callers while UNLOADING.
                    rpc:connect("a")
                    local gate_a = mare.task.token()
                    local cleaned_a = false
                    rpc:context("a"):effect(function()
                        return function()
                            gate_a:wait()
                            cleaned_a = true
                        end
                    end, "rpc-a-cleanup")

                    local d1 = rpc:disconnect("a")
                    local d2 = rpc:disconnect("a")
                    assert(d1 ~= nil and d2 ~= nil, "both overlapping disconnect calls must return a Future")

                    local done1, done2 = false, false
                    local w1 = d1:next(function() done1 = true end)
                    local w2 = d2:next(function() done2 = true end)
                    cordis.tick(booted.host)
                    mare.task.sleep(10)
                    local first_wait_ok = (not cleaned_a) and (not done1) and (not done2)

                    gate_a:cancel()
                    w1:await()
                    w2:await()
                    local second_wait_ok = cleaned_a and done1 and done2 and (rpc:context("a") == nil)

                    -- Subcase B: direct fiber:dispose() started externally; repeat dispose() returns nil
                    -- while fiber is UNLOADING, yet rpc:disconnect("b") awaits terminal DISPOSED.
                    local f_b = rpc:connect("b")
                    local gate_b = mare.task.token()
                    local cleaned_b = false
                    rpc:context("b"):effect(function()
                        return function()
                            gate_b:wait()
                            cleaned_b = true
                        end
                    end, "rpc-b-cleanup")

                    local direct = f_b:dispose()
                    cordis.tick(booted.host)
                    local repeat_nil = (f_b.state == cordis.FiberState.UNLOADING) and (f_b:dispose() == nil)

                    local d_b = rpc:disconnect("b")
                    assert(d_b ~= nil, "rpc:disconnect must wait for DISPOSED even when repeat dispose() is nil")
                    local done_b = false
                    local w_b = d_b:next(function() done_b = true end)
                    cordis.tick(booted.host)
                    mare.task.sleep(10)
                    local third_wait_ok = (not cleaned_b) and (not done_b)

                    gate_b:cancel()
                    direct:await()
                    w_b:await()
                    local states_ok = cleaned_b and done_b
                        and f_b.state == cordis.FiberState.DISPOSED
                        and rpc:context("b") == nil
                        and rpc:disconnect("b") == nil

                    return first_wait_ok, second_wait_ok, repeat_nil, third_wait_ok, states_ok
                    "#,
            )
            .await;

        assert!(first_wait_ok);
        assert!(second_wait_ok);
        assert!(repeat_nil);
        assert!(third_wait_ok);
        assert!(states_ok);

        let unconfirmed = k.shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2)).await;
        assert!(unconfirmed.is_empty(), "{unconfirmed:?}");
    })
    .await;
}

/// Truthful observation on the real Rust `mlua`/Tokio host:
/// When a `scope.spawn` coroutine (`cordis.async` / `startTask`) suspended on a native latch
/// (`mare.task.token():wait()`) is cancelled EXTERNALLY (directly via `Scope::spawn`'s `TaskHandle` /
/// Tokio abort, bypassing `cordis`'s `startTask` `cancel()` wrapper that calls `reject(M.CANCELLED)`),
/// `pcall` never returns inside `startTask` so the outer `Future` remains `PENDING`, leaving
/// `root:close()` / `shutdown_until()` pending past its deadline and reporting the plugin unsettled.
/// Conversely, internal `fiber:dispose()` cancellation (using `startTask`'s `cancel()` closure)
/// settles `close()` cleanly.
#[tokio::test]
async fn external_native_latch_coroutine_abort_vs_internal_cancel_on_close() {
    run_local_bounded("external_native_latch_coroutine_abort_vs_internal_cancel_on_close", async {
        // Case A: Internal cancellation via Cordis `fiber:dispose()` on a LOADING fiber suspended
        // on a native latch invokes `startTask`'s cancel wrapper (`reject(M.CANCELLED)`),
        // so `close()` and `shutdown_until()` settle cleanly.
        let k_internal = kernel_with_real_host();
        k_internal.start().await.unwrap();

        let (internal_guard_closed, internal_apply_rejected): (bool, bool) = eval_async(
            &k_internal,
            r#"
                local booted = require("mare_kernel.test").boot()
                local cordis, root = booted.cordis, booted.root
                local entered = mare.task.token()
                local latch = mare.task.token()
                local guard_closed = false

                local fiber = root:use({
                    name = "internal_cancel_probe",
                    apply = function()
                        local _g <close> = setmetatable({}, {
                            __close = function()
                                guard_closed = true
                            end,
                        })
                        entered:cancel()
                        latch:wait()
                    end,
                })
                entered:wait()
                local ok = pcall(function()
                    cordis.await(booted.close())
                end)
                local _ = fiber
                return guard_closed, ok
                "#,
        )
        .await;
        assert!(internal_guard_closed);
        assert!(internal_apply_rejected, "booted.close() must settle when internal cancel runs");
        let unconfirmed_internal =
            k_internal.shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2)).await;
        assert!(unconfirmed_internal.is_empty(), "{unconfirmed_internal:?}");

        // Case B: External cancellation directly on `Scope::spawn`'s `TaskHandle` (Tokio abort,
        // bypassing `startTask`'s `cancel()` wrapper) while suspended inside an effect disposer on
        // `mare.task.token():wait()`. `pcall` never resumes so `Future` stays PENDING and `close()`
        // remains pending past `shutdown_until`.
        let k = kernel_with_real_host();
        k.start().await.unwrap();

        let (cancelled_closed, close_timed_out, close_pending_state): (bool, bool, String) = eval_async(
            &k,
            r#"
                local booted = require("mare_kernel.test").boot()
                local cordis, root = booted.cordis, booted.root
                -- Hook `root.host.capture` (the facade created in boot.lua) before `root:use(...)`
                -- so the effect's captured scope delegates `spawn` through our capture hook.
                local orig_capture = root.host.capture
                local capture_next_spawn = false
                local captured_task
                root.host.capture = function()
                    local cap = orig_capture()
                    return {
                        run = cap.run,
                        spawn = function(fn)
                            local h = cap.spawn(fn)
                            if capture_next_spawn then
                                capture_next_spawn = false
                                captured_task = h
                            end
                            return h
                        end,
                    }
                end

                local entered = mare.task.token()
                local latch = mare.task.token()
                local guard_closed = false
                local fiber = cordis.await(root:use({
                    name = "ext_abort_probe",
                    apply = function(ctx)
                        ctx:effect(function()
                            return function()
                                local _g <close> = setmetatable({}, {
                                    __close = function()
                                        guard_closed = true
                                    end,
                                })
                                entered:cancel()
                                latch:wait()
                            end
                        end, "async-latch-cleanup")
                    end,
                }))
                local _ = fiber

                capture_next_spawn = true
                local closing = booted.close()
                root.host.capture = orig_capture

                entered:wait()
                assert(captured_task ~= nil, "expected spawned task handle")
                captured_task.cancel()

                -- Allow Tokio turns for any pending Future reactions: `closing` remains pending!
                mare.task.sleep(30)
                local st = closing:state()
                local timed_out = (st == "pending")
                return guard_closed, timed_out, st
                "#,
        )
        .await;

        assert!(cancelled_closed, "external cancel must still close <close> guard");
        assert!(
            close_timed_out && close_pending_state == "pending",
            "external abort of coroutine suspended on native latch leaves close() pending: state={close_pending_state}"
        );

        // Confirm Kernel::shutdown_until bounds the wait and names the unsettled plugin.
        let unconfirmed = k.shutdown_until(tokio::time::Instant::now() + Duration::from_millis(80)).await;
        assert!(
            unconfirmed.iter().any(|n| n == "ext_abort_probe"),
            "shutdown_until must report the unsettled fiber: {unconfirmed:?}"
        );
    })
    .await;
}

/// Regression (#1117): a plugin fiber disposing itself from inside its own `apply()` (which runs
/// in a nested owner coroutine on the same task) cannot cancel that task; the host reports so,
/// the apply is not rejected with `CANCELLED`, and the disposal waits for the still-running apply.
#[tokio::test]
async fn fiber_disposing_itself_during_apply_waits_for_apply() {
    run_local_bounded("fiber_disposing_itself_during_apply_waits_for_apply", async {
        let k = kernel_with_real_host();
        register_memory_plugin(
            &k,
            "self_dispose_probe",
            r#"return {
                    name = "self_dispose_probe",
                    apply = function(ctx)
                        mare._sd_disposing = ctx.fiber:dispose()
                        mare.task.sleep(20)
                        mare._sd_settled_early = mare._sd_disposing:state() ~= "pending"
                        mare._sd_applied = true
                    end,
                }"#,
        );
        k.start().await.unwrap();
        let (applied, settled_early, disposed): (bool, bool, String) = eval_async(
            &k,
            r#"
                local cordis = require("mare_kernel.test").boot().cordis
                local deadline = mare.task.clock() + 2000
                while not mare._sd_applied and mare.task.clock() < deadline do
                    mare.task.sleep(5)
                end
                cordis.await(mare._sd_disposing)
                return mare._sd_applied == true, mare._sd_settled_early == true, mare._sd_disposing:state()
                "#,
        )
        .await;
        assert!(applied, "the self-disposing apply() keeps running to its end");
        assert!(!settled_early, "disposal settled while apply() was still running");
        assert_eq!(disposed, "fulfilled");
        let unconfirmed = k.shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2)).await;
        assert!(unconfirmed.is_empty(), "{unconfirmed:?}");
    })
    .await;
}

#[tokio::test]
async fn real_host_reload_abort_drops_unclaimed_retained_jobs() {
    run_local_bounded("real_host_reload_abort_drops_unclaimed_retained_jobs", async {
        let k = kernel_with_real_host();
        register_memory_plugin(
            &k,
            "jobs_abort_probe",
            r#"return {
                name = "jobs_abort_probe",
                apply = function()
                    mare._ja_gen = (mare._ja_gen or 0) + 1
                    if mare._ja_gen == 2 then
                        mare._ja_entered:cancel()
                        mare._ja_gate:wait()
                    end
                end,
            }"#,
        );
        k.lua()
            .load(
                r#"
                mare._ja_entered = mare.task.token()
                mare._ja_gate = mare.task.token()
                mare._dropped_gens = {}
                mare.proc = {
                    drop_unclaimed_retained_jobs = function(gen)
                        mare._dropped_gens[#mare._dropped_gens + 1] = gen
                    end,
                }
                "#,
            )
            .exec()
            .unwrap();
        k.start().await.unwrap();

        let k_rel = k.clone();
        let mut reload_task = tokio::task::spawn_local(async move { k_rel.reload(None).await });
        eval_async::<()>(&k, "mare._ja_entered:wait()").await;

        reload_task.abort();
        let _ = (&mut reload_task).await;

        let dropped_gens: Vec<u64> = k.lua().load("return mare._dropped_gens").eval().unwrap();
        assert_eq!(dropped_gens, vec![1], "aborted reload drop guard must invoke drop_unclaimed_retained_jobs");

        let unconfirmed = k.shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2)).await;
        assert!(unconfirmed.is_empty(), "{unconfirmed:?}");
    })
    .await;
}

#[tokio::test]
async fn real_host_apply_rows_abort_drops_unclaimed_retained_jobs() {
    run_local_bounded("real_host_apply_rows_abort_drops_unclaimed_retained_jobs", async {
        let k = kernel_with_real_host();
        register_memory_plugin(
            &k,
            "jobs_sim",
            r#"return {
                name = "jobs_sim",
                apply = function(ctx)
                    local retained_handle = { terminated = false }
                    ctx:effect(function()
                        return function()
                            local gen = mare._reload_gen()
                            mare._retained[gen] = retained_handle
                            mare._jobs_disposed:cancel()
                        end
                    end)
                end,
            }"#,
        );
        register_memory_plugin(
            &k,
            "rows_abort_probe",
            r#"return {
                name = "rows_abort_probe",
                config_schema = {
                    step = { type = "integer", default = 1 },
                },
                apply = function(_ctx, cfg)
                    if cfg.step == 2 then
                        mare._jobs_disposed:wait()
                        mare._ja_entered:cancel()
                        mare._ja_gate:wait()
                    end
                end,
            }"#,
        );
        let k_gen = k.clone();
        k.lua()
            .globals()
            .get::<Table>("mare")
            .unwrap()
            .set(
                "_reload_gen",
                mare_shared::lua::reg::test_sync_fn(k.lua(), move |_, ()| Ok(k_gen.reload_generation())).unwrap(),
            )
            .unwrap();
        k.lua()
            .load(
                r#"
                mare._jobs_disposed = mare.task.token()
                mare._ja_entered = mare.task.token()
                mare._ja_gate = mare.task.token()
                mare._retained = {}
                mare._dropped_gens = {}
                mare.proc = {
                    drop_unclaimed_retained_jobs = function(gen)
                        mare._dropped_gens[#mare._dropped_gens + 1] = gen
                        if mare._retained[gen] then
                            mare._retained[gen].terminated = true
                        end
                    end,
                }
                "#,
            )
            .exec()
            .unwrap();
        k.set_config(serde_json::json!({
            "plugins": {
                "jobs_sim": { "enabled": true },
                "rows_abort_probe": { "step": 1 },
            }
        }));
        k.start().await.unwrap();

        k.set_config(serde_json::json!({
            "plugins": {
                "jobs_sim": { "enabled": false },
                "rows_abort_probe": { "step": 2 },
            }
        }));
        let k_rel = k.clone();
        let mut rows_task = tokio::task::spawn_local(async move { k_rel.apply_rows_report().await });
        eval_async::<()>(&k, "mare._ja_entered:wait()").await;

        rows_task.abort();
        let _ = (&mut rows_task).await;

        let (dropped_gens, terminated): (Vec<u64>, bool) = k
            .lua()
            .load("return mare._dropped_gens, mare._retained[1] ~= nil and mare._retained[1].terminated == true")
            .eval()
            .unwrap();
        assert_eq!(dropped_gens, vec![1], "aborted apply_rows_report must invoke drop_unclaimed_retained_jobs");
        assert!(terminated, "unclaimed retained job must be terminated on apply_rows_report drop");

        let unconfirmed = k.shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2)).await;
        assert!(unconfirmed.is_empty(), "{unconfirmed:?}");
    })
    .await;
}
