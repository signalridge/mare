//! Plugin kernel lifecycle: everything registered through a ctx is reclaimed on dispose,
//! services shadow and un-shadow, reload re-applies dependents, cycles are rejected.

use mare_kernel::{Kernel, Origin, PluginSource};
use mare_plugin::{self as lua, Env, Mode};
use mare_shared::ui::UiShared;

#[path = "kernel_contracts.rs"]
mod contracts;

const REGISTRY: &str = r#"
return {
  name = "registry",
  provide = { "registry" },
  apply = function(ctx)
    local items = {}
    ctx:provide("registry", {
      items = items,
      add = function(self, caller, name)
        items[name] = true
        caller:on_dispose(function() items[name] = nil end)
      end,
      count = function(self, caller)
        local n = 0
        for _ in pairs(items) do n = n + 1 end
        return n
      end,
    })
  end,
}
"#;

const CONSUMER: &str = r#"
return {
  name = "consumer",
  inject = { "registry" },
  apply = function(ctx)
    ctx.registry:add("a")
    ctx.registry:add("b")
    ctx:on("ping", function(n) mare._pings = (mare._pings or 0) + n end)
    _G.leak = true -- stays in this plugin's env
    mare._std_patch = pcall(function() string.evil = 1 end)
    ctx:on("ask", function() return "consumer" end)
    ctx:on("rewrite", function(v) return v .. "+c" end)
    ctx:spawn(function() mare.task.sleep(1e9) end)
    ctx:on_dispose(function() mare._disposed = (mare._disposed or 0) + 1 end)
  end,
}
"#;

const SHADOW: &str = r#"
return {
  name = "shadow",
  provide = { "registry" },
  inject = { "registry" },
  apply = function(ctx)
    local inner = ctx:service("registry")
    ctx:provide("registry", setmetatable({ shadowed = true }, { __index = inner }))
  end,
}
"#;

fn src(name: &str, code: &'static str) -> PluginSource {
    PluginSource { name_hint: name.into(), origin: Origin::User, path: None, code: Some(code.as_bytes()) }
}

fn kernel() -> Kernel {
    let l = lua::new_lua().unwrap();
    let env = Env {
        cwd: std::env::current_dir().unwrap(),
        mode: Mode::Child,
        ui: UiShared::new(),
        config: Default::default(),
        args: serde_json::Value::Null,
    };
    lua::install(&l, &env).unwrap();
    let k = Kernel::new(l, Default::default()).unwrap();
    let contracts = k
        .lua()
        .load(
            r#"return {
      registry = { required = { "add", "count" } },
      svc = {}, base = {}, x = {}, y = {}, rapid = {},
    }"#,
        )
        .eval()
        .unwrap();
    k.install_service_contracts(contracts).unwrap();
    k
}

#[tokio::test]
async fn dispose_reclaims_everything() {
    // Lua is !Send: everything touching the VM runs on a LocalSet (actor model)
    tokio::task::LocalSet::new().run_until(dispose_reclaims_everything_inner()).await
}

async fn dispose_reclaims_everything_inner() {
    let k = kernel();
    let defs = vec![k.load_def(&src("registry", REGISTRY)).unwrap(), k.load_def(&src("consumer", CONSUMER)).unwrap()];
    k.set_defs(defs);
    k.start().await.unwrap();
    assert!(k.is_active("consumer"));
    let lua = k.lua().clone();
    let count = || -> i64 { lua.load("return _G.__reg:count(nil)").eval().unwrap() };
    lua.globals().set("__reg", k.service("registry").unwrap()).unwrap();
    assert_eq!(count(), 2);

    // events: emit / bail / waterfall
    k.emit("ping", mlua::MultiValue::from_vec(vec![mlua::Value::Integer(3)])).await;
    let m: mlua::Table = lua.globals().get("mare").unwrap();
    assert_eq!(m.get::<i64>("_pings").unwrap(), 3);
    assert!(lua.globals().get::<Option<bool>>("leak").unwrap().is_none(), "plugin globals are isolated");
    assert!(!m.get::<bool>("_std_patch").unwrap(), "standard library is read-only");
    let v = k.bail("ask", mlua::MultiValue::new()).await;
    assert_eq!(v.as_string().unwrap().to_str().unwrap(), "consumer");
    let v = k.waterfall("rewrite", mlua::Value::String(lua.create_string("x").unwrap()), mlua::MultiValue::new()).await;
    assert_eq!(v.as_string().unwrap().to_str().unwrap(), "x+c");

    let listeners_before = k.total_listeners();
    assert!(k.resource_count("consumer") >= 6);
    k.dispose_plugin("consumer").await;
    assert!(!k.is_active("consumer"));
    assert_eq!(count(), 0, "items registered through ctx are removed");
    assert_eq!(k.total_listeners(), listeners_before - 3, "listeners removed");
    assert_eq!(m.get::<i64>("_disposed").unwrap(), 1);
    assert_eq!(k.bail("ask", mlua::MultiValue::new()).await, mlua::Value::Nil);

    // reload the provider: the dependent consumer is re-applied too
    let applied = k.reload(Some("registry")).await.unwrap();
    assert!(applied.contains(&"consumer".to_string()) && applied.contains(&"registry".to_string()));
    lua.globals().set("__reg", k.service("registry").unwrap()).unwrap();
    assert_eq!(count(), 2);
    k.shutdown().await;
    assert_eq!(k.total_listeners(), 0);
}

#[tokio::test]
async fn waterfall_checked_stops_on_listener_error() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let err_def = k
                .load_def(&src(
                    "fail_wf",
                    r#"return { name = "fail_wf", apply = function(ctx)
                        ctx:on("ok_wf", function(v) return v .. "+ok" end)
                        ctx:on("fail_wf", function() error("boom") end)
                        ctx:on_local("fail_wf_local", function() error("local_boom") end)
                    end }"#,
                ))
                .unwrap();
            k.set_defs(vec![err_def]);
            k.start().await.unwrap();
            let lua = k.lua().clone();
            let ok = k
                .waterfall_checked(
                    "ok_wf",
                    mlua::Value::String(lua.create_string("x").unwrap()),
                    mlua::MultiValue::new(),
                )
                .await
                .unwrap();
            assert_eq!(ok.as_string().unwrap().to_str().unwrap(), "x+ok");
            let open = k
                .waterfall("fail_wf", mlua::Value::String(lua.create_string("orig").unwrap()), mlua::MultiValue::new())
                .await;
            assert_eq!(open.as_string().unwrap().to_str().unwrap(), "orig");
            assert!(
                k.waterfall_checked(
                    "fail_wf",
                    mlua::Value::String(lua.create_string("orig").unwrap()),
                    mlua::MultiValue::new()
                )
                .await
                .is_err()
            );
            assert!(
                k.waterfall_checked_local(
                    "fail_wf_local",
                    mlua::Value::String(lua.create_string("orig").unwrap()),
                    mlua::MultiValue::new()
                )
                .await
                .is_err()
            );
            k.shutdown().await;
        })
        .await
}

#[tokio::test]
async fn shadowing_and_cycles() {
    // Lua is !Send: everything touching the VM runs on a LocalSet (actor model)
    tokio::task::LocalSet::new().run_until(shadowing_and_cycles_inner()).await
}

async fn shadowing_and_cycles_inner() {
    let k = kernel();
    let defs = vec![k.load_def(&src("registry", REGISTRY)).unwrap(), k.load_def(&src("shadow", SHADOW)).unwrap()];
    k.set_defs(defs);
    k.start().await.unwrap();
    let svc = k.service("registry").unwrap();
    assert!(svc.as_table().unwrap().get::<bool>("shadowed").unwrap());
    k.dispose_plugin("shadow").await;
    let svc = k.service("registry").unwrap();
    assert!(svc.as_table().unwrap().get::<Option<bool>>("shadowed").unwrap().is_none());

    let a = k.load_def(&src("a", r#"return { name = "a", provide = {"x"}, inject = {"y"} }"#)).unwrap();
    let b = k.load_def(&src("b", r#"return { name = "b", provide = {"y"}, inject = {"x"} }"#)).unwrap();
    assert!(Kernel::resolve(&[a, b]).is_err());
}

fn src_at(name: &str, origin: Origin, code: &'static str) -> PluginSource {
    PluginSource { name_hint: name.into(), origin, path: None, code: Some(code.as_bytes()) }
}

#[tokio::test]
async fn user_override_beats_builtin_regardless_of_apply_order() {
    tokio::task::LocalSet::new().run_until(override_inner()).await
}

async fn override_inner() {
    let k = kernel();
    let defs = vec![
        k.load_def(&src_at("base", Origin::Builtin, r#"return { name = "base", provide = {"base"}, apply = function(ctx) ctx:provide("base", {}) end }"#)).unwrap(),
        // builtin with a dependency → applied after the user override in topological order
        k.load_def(&src_at("svc-builtin", Origin::Builtin, r#"return { name = "svc-builtin", inject = {"base"}, provide = {"svc"}, apply = function(ctx) ctx:provide("svc", { who = "builtin" }) end }"#)).unwrap(),
        k.load_def(&src_at("svc-user", Origin::User, r#"return { name = "svc-user", provide = {"svc"}, apply = function(ctx) ctx:provide("svc", { who = "user" }) end }"#)).unwrap(),
    ];
    k.set_defs(defs);
    k.start().await.unwrap();
    let who = |k: &Kernel| k.service("svc").unwrap().as_table().unwrap().get::<String>("who").unwrap();
    assert_eq!(who(&k), "user");
    k.reload(Some("svc-builtin")).await.unwrap();
    assert_eq!(who(&k), "user", "reloading the builtin must not shadow the user override");
    k.dispose_plugin("svc-user").await;
    assert_eq!(who(&k), "builtin");
}

#[tokio::test]
async fn cycles_only_fail_their_members() {
    tokio::task::LocalSet::new().run_until(cycles_inner()).await
}

async fn cycles_inner() {
    let k = kernel();
    let defs = vec![
        k.load_def(&src("a", r#"return { name = "a", provide = {"x"}, inject = {"y"} }"#)).unwrap(),
        k.load_def(&src("b", r#"return { name = "b", provide = {"y"}, inject = {"x"} }"#)).unwrap(),
        k.load_def(&src("c", r#"return { name = "c", optional = {"x"} }"#)).unwrap(),
    ];
    k.set_defs(defs);
    k.start().await.unwrap();
    assert!(k.is_active("c"), "independent plugins still start");
    assert!(!k.is_active("a") && !k.is_active("b"));
    assert!(k.problems().iter().any(|p| p.contains("circular")));
}

#[tokio::test]
async fn held_service_reference_falls_back_after_provider_dispose() {
    tokio::task::LocalSet::new().run_until(fallback_inner()).await
}

async fn fallback_inner() {
    let k = kernel();
    let defs = vec![
        k.load_def(&src_at("svc-a", Origin::Builtin, r#"return { name = "svc-a", provide = {"svc"}, apply = function(ctx) ctx:provide("svc", { who = function() return "a" end }) end }"#)).unwrap(),
        k.load_def(&src_at("svc-b", Origin::User, r#"return { name = "svc-b", provide = {"svc"}, apply = function(ctx) ctx:provide("svc", { who = function() return "b" end }) end }"#)).unwrap(),
        // the consumer keeps its reference (and a bare method reference) from apply time
        k.load_def(&src_at("holder", Origin::User, r#"return { name = "holder", inject = {"svc"}, apply = function(ctx)
            mare._held = ctx.svc
            mare._who = ctx.svc.who
          end }"#)).unwrap(),
    ];
    k.set_defs(defs);
    k.start().await.unwrap();
    let lua = k.lua().clone();
    let call = || -> (String, String) { lua.load("return mare._held:who(), mare._who(mare._held)").eval().unwrap() };
    assert_eq!(call(), ("b".into(), "b".into()));
    // the provider the holder was given goes away: the same references now reach the next one
    k.dispose_plugin("svc-b").await;
    assert_eq!(call(), ("a".into(), "a".into()));
    k.dispose_plugin("svc-a").await;
    let err = lua.load("return mare._held:who()").eval::<String>().unwrap_err().to_string();
    assert!(err.contains("no longer available"), "{err}");
}

fn file_src(dir: &std::path::Path, name: &str, code: &str) -> PluginSource {
    let p = dir.join(format!("{name}.lua"));
    std::fs::write(&p, code).unwrap();
    PluginSource { name_hint: name.into(), origin: Origin::User, path: Some(p), code: None }
}

#[tokio::test]
async fn a_full_reload_keeps_a_plugin_whose_new_definition_cannot_start() {
    tokio::task::LocalSet::new().run_until(reload_keeps_old_inner()).await
}

async fn reload_keeps_old_inner() {
    let k = kernel();
    let d = tempfile::tempdir().unwrap();
    let a = file_src(
        d.path(),
        "a",
        r#"return { name = "a", provide = {"x"}, apply = function(ctx) mare._a = "v1"; ctx:provide("x", {}) end }"#,
    );
    let b = file_src(
        d.path(),
        "b",
        r#"return { name = "b", provide = {"y"}, inject = {"x"}, apply = function(ctx) ctx:provide("y", {}) end }"#,
    );
    k.set_defs(vec![k.load_def(&a).unwrap(), k.load_def(&b).unwrap()]);
    k.start().await.unwrap();
    // a's new definition closes a cycle with b (SPEC §3.6 part five item 4: the old one stays)
    std::fs::write(
        a.path.as_ref().unwrap(),
        r#"return { name = "a", provide = {"x"}, inject = {"y"}, apply = function(ctx) mare._a = "v2"; ctx:provide("x", {}) end }"#,
    )
    .unwrap();
    k.reload(None).await.unwrap();
    assert!(k.is_active("a") && k.is_active("b"), "neither is dropped: {:?}", k.problems());
    let v: String = k.lua().load("return mare._a").eval().unwrap();
    assert_eq!(v, "v1", "a runs its previous definition");
    assert!(k.problems().iter().any(|p| p.contains("keeping the running one")), "{:?}", k.problems());
}

#[tokio::test]
async fn once_listeners_timers_and_task_errors_reach_the_ui() {
    tokio::task::LocalSet::new().run_until(once_timers_inner()).await
}

async fn once_timers_inner() {
    let k = kernel();
    let def = k
        .load_def(&src(
            "t",
            r#"return { name = "t", apply = function(ctx)
              mare._once, mare._every, mare._errors = 0, 0, {}
              ctx:once("ping", function() mare._once = mare._once + 1 end)
              ctx:on("pong", function() mare._pong = (mare._pong or 0) + 1 end, { once = true })
              ctx:after(5, function() mare._after = true end)
              ctx:every(5, function() mare._every = mare._every + 1; return mare._every < 3 end)
              ctx:on("kernel/error", function(ev) table.insert(mare._errors, ev.message) end)
              ctx:spawn(function() error("task boom") end)
              ctx:after(1, function() error("timer boom") end)
              ctx:on_dispose(function() error("dispose boom") end)
            end }"#,
        ))
        .unwrap();
    k.set_defs(vec![def]);
    k.start().await.unwrap();
    for _ in 0..2 {
        k.emit("ping", mlua::MultiValue::new()).await;
        k.emit("pong", mlua::MultiValue::new()).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let (once, pong, after, every): (i64, i64, bool, i64) =
        k.lua().load("return mare._once, mare._pong, mare._after == true, mare._every").eval().unwrap();
    assert_eq!((once, pong, after, every), (1, 1, true, 3));
    let errors: Vec<String> = k.lua().load("return mare._errors").eval().unwrap();
    let all = errors.join("\n");
    assert!(all.contains("task boom") && all.contains("timer boom"), "{all}");
    // a dispose hook's error is shown too (the listener is gone by then: count the event)
    let seen = std::rc::Rc::new(std::cell::Cell::new(false));
    let s2 = seen.clone();
    let root = mare_kernel::root_ctx(&k).unwrap();
    let id = root.borrow::<mare_kernel::Ctx>().unwrap().id;
    let f = k
        .lua()
        .create_function(move |_, ev: mlua::Table| {
            if ev.get::<String>("message")?.contains("dispose boom") {
                s2.set(true);
            }
            Ok(())
        })
        .unwrap();
    k.on(id, "kernel/error", f, 0).unwrap();
    k.dispose_plugin("t").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(seen.get());
}

/// The timers a schedule plugin builds on (SPEC §3 kernel, §5.3 `schedule`): the handle cancels
/// one, and unloading the plugin stops the rest.
#[tokio::test]
async fn timers_stop_when_aborted_or_when_their_plugin_is_disposed() {
    tokio::task::LocalSet::new().run_until(timers_stop_inner()).await
}

async fn timers_stop_inner() {
    let k = kernel();
    let def = k
        .load_def(&src(
            "sched",
            r#"return { name = "sched", apply = function(ctx)
              mare._a, mare._b = 0, 0
              local a = ctx:every(2, function() mare._a = mare._a + 1 end)
              ctx:every(2, function() mare._b = mare._b + 1 end)
              mare._stop_a = function() a:abort() end
            end }"#,
        ))
        .unwrap();
    k.set_defs(vec![def]);
    k.start().await.unwrap();
    fn count(k: &Kernel) -> (i64, i64) {
        k.lua().load("return mare._a, mare._b").eval().unwrap()
    }
    async fn wait_until(k: &Kernel, f: impl Fn((i64, i64)) -> bool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(crate::common::WAIT_SECS);
        while !f(count(k)) {
            assert!(std::time::Instant::now() < end, "timers stuck at {:?}", count(k));
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
    wait_until(&k, |(a, b)| a >= 2 && b >= 2).await;
    k.lua().load("mare._stop_a()").exec().unwrap();
    let (a, b0) = count(&k);
    // the other timer keeps going meanwhile
    wait_until(&k, |(_, b)| b >= b0 + 3).await;
    assert_eq!(count(&k).0, a, "an aborted timer never fires again");
    k.dispose_plugin("sched").await;
    let (_, b) = count(&k);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(count(&k), (a, b), "disposing the plugin stops its timers");
}

#[tokio::test]
async fn a_policy_listener_without_timeout_ms_gets_the_default_and_denies() {
    tokio::task::LocalSet::new().run_until(policy_default_inner()).await
}

async fn policy_default_inner() {
    let l = lua::new_lua().unwrap();
    let env = Env {
        cwd: std::env::current_dir().unwrap(),
        mode: Mode::Child,
        ui: UiShared::new(),
        config: Default::default(),
        args: serde_json::Value::Null,
    };
    lua::install(&l, &env).unwrap();
    let k = Kernel::new(l, serde_json::json!({ "policy_timeout_ms": 200 })).unwrap();
    let def = k
        .load_def(&src(
            "slow",
            r#"return { name = "slow", apply = function(ctx)
              ctx:on("check", function() mare.task.sleep(60000); return "allow" end)
            end }"#,
        ))
        .unwrap();
    k.set_defs(vec![def]);
    k.start().await.unwrap();
    let t0 = std::time::Instant::now();
    let v = k.policy("check", mlua::MultiValue::new()).await.unwrap();
    assert_eq!(v.get::<String>("decision").unwrap(), "deny");
    assert!(v.get::<String>("reason").unwrap().contains("timed out after 200ms"));
    assert!(t0.elapsed() < std::time::Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(mare_kernel::DEFAULT_POLICY_TIMEOUT, std::time::Duration::from_secs(30));
}

#[tokio::test]
async fn the_watchdog_abort_is_not_swallowed_by_pcall() {
    tokio::task::LocalSet::new().run_until(watchdog_inner()).await
}

async fn watchdog_inner() {
    let k = kernel();
    let _w = mare_kernel::install_watchdog(k.lua(), std::time::Duration::from_millis(200)).unwrap();
    // let the tick task run once, then spin inside a loop of pcalls
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let f: mlua::Function =
        k.lua().load("return function() while true do pcall(function() while true do end end) end end").eval().unwrap();
    let t0 = std::time::Instant::now();
    let e = f.call_async::<()>(()).await.unwrap_err().to_string();
    assert!(e.contains("watchdog"), "{e}");
    assert!(t0.elapsed() < std::time::Duration::from_secs(10), "{:?}", t0.elapsed());
    // a single pcall around a runaway loop doesn't let the callback go on either
    let g: mlua::Function =
        k.lua().load("return function() pcall(function() while true do end end); return 'went on' end").eval().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(g.call_async::<String>(()).await.is_err());
    // after the runtime made progress, Lua runs normally again
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let ok: i64 = k.lua().load("local n = 0 for i = 1, 1000 do n = n + i end return n").eval_async().await.unwrap();
    assert_eq!(ok, 500500);
}

#[tokio::test]
async fn a_full_event_tap_drops_and_coalesces_ui_events_but_blocks_for_must_deliver_ones() {
    tokio::task::LocalSet::new().run_until(tap_inner()).await
}

async fn tap_inner() {
    let k = kernel();
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    k.add_tap(tx);
    for _ in 0..5 {
        k.emit("status/changed", mlua::MultiValue::new()).await;
    }
    let names = |rx: &mut tokio::sync::mpsc::Receiver<mare_kernel::TapEvent>| {
        let mut v = vec![];
        while let Ok(ev) = rx.try_recv() {
            v.push((ev.name, ev.payload));
        }
        v
    };
    assert_eq!(names(&mut rx).len(), 2, "the channel is bounded: the rest were dropped");
    k.emit("status/changed", mlua::MultiValue::new()).await;
    let got = names(&mut rx);
    assert_eq!(got[0].0, "kernel/tap-dropped");
    assert_eq!(got[0].1["count"], 3, "the drops are reported as one event");
    assert_eq!(got[1].0, "status/changed");
    // full again: a must-deliver event waits for room instead of being dropped
    k.emit("status/changed", mlua::MultiValue::new()).await;
    k.emit("status/changed", mlua::MultiValue::new()).await;
    let k2 = k.clone();
    let done = tokio::task::spawn_local(async move { k2.emit("agent/turn-end", mlua::MultiValue::new()).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!done.is_finished(), "the producer waits while the tap is full");
    rx.recv().await.unwrap();
    done.await.unwrap();
    let rest: Vec<String> = names(&mut rx).into_iter().map(|(n, _)| n).collect();
    assert_eq!(rest, ["status/changed", "agent/turn-end"]);
}

#[tokio::test]
async fn a_filtered_tap_gets_only_the_events_it_wants() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (tx, mut only) = tokio::sync::mpsc::channel(8);
            k.add_tap_filtered(tx, |e| e == "status/changed");
            let (tx, mut all) = tokio::sync::mpsc::channel(8);
            k.add_tap(tx);
            for ev in ["agent/turn-end", "status/changed", "ui/notify"] {
                k.emit(ev, mlua::MultiValue::new()).await;
            }
            let names = |rx: &mut tokio::sync::mpsc::Receiver<mare_kernel::TapEvent>| {
                std::iter::from_fn(|| rx.try_recv().ok()).map(|ev| ev.name).collect::<Vec<_>>()
            };
            assert_eq!(names(&mut only), ["status/changed"]);
            assert_eq!(names(&mut all), ["agent/turn-end", "status/changed", "ui/notify"]);
        })
        .await
}

/// Private provider hooks can contain credentials and must never reach any frontend tap.
#[tokio::test]
async fn provider_hooks_remain_internal_even_for_unfiltered_taps() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let def = k
                .load_def(&src(
                    "provider-hooks",
                    r#"return {
            name = "provider-hooks", apply = function(ctx)
                ctx:on_local("provider/request", function(w) w.rewritten = true; return w end)
                ctx:on_local("provider/transport", function() return "handled" end)
                ctx:on_local("provider/event", function() mare._provider_event = true end)
            end,
        }"#,
                ))
                .unwrap();
            k.set_defs(vec![def]);
            k.start().await.unwrap();
            let (tx, mut all) = tokio::sync::mpsc::channel(16);
            k.add_tap(tx);
            let (tx, mut filtered) = tokio::sync::mpsc::channel(16);
            k.add_tap_filtered(tx, |_| true);
            let lua = k.lua();
            let wire: mlua::Value =
                lua.load(r#"return {headers = {authorization = "synthetic-secret"}}"#).eval().unwrap();
            let rewritten = k.waterfall_local("provider/request", wire.clone(), mlua::MultiValue::new()).await;
            assert!(rewritten.as_table().unwrap().get::<bool>("rewritten").unwrap());
            let result = k.bail_local("provider/transport", mlua::MultiValue::from_vec(vec![wire.clone()])).await;
            assert_eq!(result.as_string().unwrap().to_str().unwrap(), "handled");
            k.emit_local("provider/event", mlua::MultiValue::from_vec(vec![wire])).await;
            assert!(lua.globals().get::<mlua::Table>("mare").unwrap().get::<bool>("_provider_event").unwrap());
            k.emit("status/changed", mlua::MultiValue::new()).await;
            for rx in [&mut all, &mut filtered] {
                let events = std::iter::from_fn(|| rx.try_recv().ok()).map(|e| e.name).collect::<Vec<_>>();
                assert_eq!(events, ["status/changed"]);
            }
        })
        .await
}

/// SPEC §3.2.1 stage 2: a plugin file's top level may only `return { ... }`. Reading `mare` /
/// `require` / io there, or setting a global, is refused when the definition loads; pure
/// standard-library helpers for constant tables are fine, and `apply` sees the normal env.
#[tokio::test]
async fn plugin_top_level_may_only_return_its_table() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            for (name, code, what) in [
                ("reads-mare", "local fs = mare.fs\nreturn { name = 'reads-mare' }", "reads `mare`"),
                ("requires", "local x = require('reqs.x')\nreturn {}", "reads `require`"),
                ("prints", "print('hi')\nreturn {}", "reads `print`"),
                ("sets-global", "helper = 1\nreturn {}", "sets `helper`"),
                ("via-g", "_G.helper = 1\nreturn {}", "sets `helper`"),
            ] {
                let err = k.load_def(&src(name, code)).err().unwrap_or_else(|| panic!("{name} loaded")).to_string();
                assert!(err.contains("top level of a plugin file may only") && err.contains(what), "{name}: {err}");
                assert!(err.contains(name), "the error names the plugin: {err}");
                assert!(err.contains(&format!("builtin/{name}.lua")), "the error names the file: {err}");
            }
            for (name, code, what) in [
                ("returns-nothing", "local t = {}", "returned nil"),
                ("returns-string", "return 'x'", "returned string"),
            ] {
                let err = k.load_def(&src(name, code)).err().unwrap_or_else(|| panic!("{name} loaded")).to_string();
                assert!(err.contains("must end in `return { ... }`") && err.contains(what), "{name}: {err}");
                assert!(err.contains(&format!("builtin/{name}.lua")), "the error names the file: {err}");
            }
            let def = k
                .load_def(&src(
                    "pure",
                    r#"local LEVELS = {}
                    for i, n in ipairs({ "low", "high" }) do LEVELS[n] = i end
                    local FMT = string.format("%s-%d", "x", math.max(1, 2))
                    return { name = "pure", levels = LEVELS, fmt = FMT, apply = function() return mare ~= nil end }"#,
                ))
                .unwrap();
            assert_eq!(def.table.get::<String>("fmt").unwrap(), "x-2");
            assert!(def.env.get::<mlua::Value>("mare").unwrap().is_table(), "the normal env is back after loading");
            let apply: mlua::Function = def.table.get("apply").unwrap();
            assert!(apply.call::<bool>(()).unwrap(), "apply reads mare");
            def.env.set("later", 1).unwrap();
            assert_eq!(def.env.get::<i64>("later").unwrap(), 1, "globals can be set after loading");
        })
        .await
}

const FOLLOWER: &str = r#"
return {
  name = "follower",
  apply = function(ctx)
    ctx:with_service("registry", function(reg, scope)
      mare._runs = (mare._runs or 0) + 1
      reg:add(scope.name)
    end)
  end,
}
"#;

fn items(svc: &mlua::Value) -> Vec<String> {
    let t: mlua::Table = svc.as_table().unwrap().get("items").unwrap();
    t.pairs::<String, bool>().map(|p| p.unwrap().0).collect()
}

#[tokio::test]
async fn with_service_follows_the_provider() {
    tokio::task::LocalSet::new().run_until(with_service_inner()).await
}

async fn with_service_inner() {
    let k = kernel();
    // the follower applies first and doesn't depend on the registry
    let registry = k.load_def(&src("registry", REGISTRY)).unwrap();
    k.set_defs(vec![k.load_def(&src("follower", FOLLOWER)).unwrap(), registry.clone()]);
    k.start().await.unwrap();
    let lua = k.lua().clone();
    let runs = || -> i64 { lua.load("return mare._runs or 0").eval().unwrap() };
    // a provider that starts later: fn runs during its `provide`, as the caller (scope.name)
    assert_eq!(runs(), 1);
    let first = k.service("registry").unwrap();
    assert_eq!(items(&first), ["follower"]);

    // the provider restarts: its registration goes with it, fn runs again for the new one,
    // and the follower itself is not reloaded
    let applied = k.reload(Some("registry")).await.unwrap();
    assert_eq!(applied, ["registry"]);
    assert_eq!(runs(), 2);
    assert!(items(&first).is_empty(), "disposed with the old provider");
    let second = k.service("registry").unwrap();
    assert_eq!(items(&second), ["follower"]);

    // provider gone: withdrawn, nothing runs; back: runs again
    k.dispose_plugin("registry").await;
    assert!(items(&second).is_empty());
    assert_eq!(runs(), 2);
    k.apply(&registry).await.unwrap();
    assert_eq!(runs(), 3);
    let third = k.service("registry").unwrap();
    assert_eq!(items(&third), ["follower"]);

    // service already up: fn runs immediately (the old run is withdrawn with the old caller)
    k.reload(Some("follower")).await.unwrap();
    assert_eq!(runs(), 4);
    assert_eq!(items(&third), ["follower"]);

    // the caller goes away: withdrawn, and a provider restart no longer runs fn
    k.dispose_plugin("follower").await;
    assert!(items(&third).is_empty(), "disposed with the caller");
    k.reload(Some("registry")).await.unwrap();
    assert_eq!(runs(), 4);
    assert!(items(&k.service("registry").unwrap()).is_empty());
    k.shutdown().await;
}

/// Let the spawned local tasks (a shadowed provider's run being withdrawn) finish.
async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn with_service_moves_to_a_shadowing_provider_and_back() {
    tokio::task::LocalSet::new().run_until(with_service_shadow_inner()).await
}

async fn with_service_shadow_inner() {
    let k = kernel();
    let user: &'static str = REGISTRY.replace("name = \"registry\"", "name = \"registry-user\"").leak();
    let user = k.load_def(&src_at("registry-user", Origin::User, user)).unwrap();
    k.set_defs(vec![
        k.load_def(&src_at("registry", Origin::Builtin, REGISTRY)).unwrap(),
        k.load_def(&src("follower", FOLLOWER)).unwrap(),
        user.clone(),
    ]);
    k.start().await.unwrap();
    settle().await;
    let shadow = k.service("registry").unwrap();
    assert_eq!(items(&shadow), ["follower"]);
    // the shadowing provider goes away: fn reruns on the builtin it falls back to
    k.dispose_plugin("registry-user").await;
    let builtin = k.service("registry").unwrap();
    assert_eq!((items(&shadow).len(), items(&builtin)), (0, vec!["follower".to_string()]));
    // a higher-ranked provider shadows it again: the old run is withdrawn first (asynchronously,
    // as Cordis unloads before it reloads), then fn reruns
    k.apply(&user).await.unwrap();
    settle().await;
    let shadow = k.service("registry").unwrap();
    assert_eq!((items(&builtin).len(), items(&shadow)), (0, vec!["follower".to_string()]));
    k.shutdown().await;
}

#[tokio::test]
async fn with_service_serializes_rapid_replacements() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let lua = k.lua();
            let gate = std::rc::Rc::new(tokio::sync::Notify::new());
            let wait = gate.clone();
            lua.globals()
                .set(
                    "wait_for_cleanup",
                    lua.create_async_function(move |_, ()| {
                        let wait = wait.clone();
                        async move {
                            wait.notified().await;
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals().set("root", mare_kernel::root_ctx(&k).unwrap()).unwrap();
            lua.load(
                r#"
            events = {}
            root:provide("rapid", { name = "A" })
            root:with_service("rapid", function(service, scope)
                local name = service.name
                table.insert(events, "start " .. name)
                scope:on_dispose(function()
                    table.insert(events, "cleanup begin " .. name)
                    wait_for_cleanup()
                    table.insert(events, "cleanup end " .. name)
                end)
            end)
            root:provide("rapid", { name = "B" })
            root:provide("rapid", { name = "C" })
        "#,
            )
            .exec()
            .unwrap();
            settle().await;
            let events = || lua.load("return table.concat(events, ',')").eval::<String>().unwrap();
            assert_eq!(events(), "start A,cleanup begin A");
            lua.load(r#"root:provide("rapid", { name = "D" })"#).exec().unwrap();
            assert_eq!(events(), "start A,cleanup begin A");
            gate.notify_one();
            settle().await;
            assert_eq!(events(), "start A,cleanup begin A,cleanup end A,start D");
        })
        .await;
}

#[tokio::test]
async fn with_service_disposal_joins_in_flight_cleanup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for mode in 0..3 {
                let dispose_owner = mode != 0;
                let k = kernel();
                let lua = k.lua();
                let gate = std::rc::Rc::new(tokio::sync::Notify::new());
                let wait = gate.clone();
                lua.globals()
                    .set(
                        "wait_for_cleanup",
                        lua.create_async_function(move |_, ()| {
                            let wait = wait.clone();
                            async move {
                                wait.notified().await;
                                Ok(())
                            }
                        })
                        .unwrap(),
                    )
                    .unwrap();
                let a = mare_kernel::root_ctx(&k).unwrap();
                let owner = mare_kernel::root_ctx(&k).unwrap();
                let id = if dispose_owner {
                    owner.borrow::<mare_kernel::Ctx>().unwrap().id
                } else {
                    a.borrow::<mare_kernel::Ctx>().unwrap().id
                };
                lua.globals().set("a", a).unwrap();
                lua.globals().set("owner", owner).unwrap();
                lua.globals().set("b", mare_kernel::root_ctx(&k).unwrap()).unwrap();
                lua.load(
                    r#"
                events = {}
                a:provide("rapid", { name = "A" })
                a:on_dispose(function() table.insert(events, "provider disposed") end)
                stop = owner:with_service("rapid", function(service, scope)
                    local name = service.name
                    table.insert(events, "start " .. name)
                    scope:on_dispose(function()
                        table.insert(events, "cleanup begin " .. name)
                        wait_for_cleanup()
                        table.insert(events, "cleanup end " .. name)
                    end)
                end)
                b:provide("rapid", { name = "B" })
            "#,
                )
                .exec()
                .unwrap();
                settle().await;
                if mode == 2 {
                    lua.load("stop()").exec().unwrap();
                }
                let kernel = k.clone();
                let task = tokio::task::spawn_local(async move { kernel.dispose_ctx(id).await });
                settle().await;
                let events = || lua.load("return table.concat(events, ',')").eval::<String>().unwrap();
                assert!(!task.is_finished(), "disposal must wait for cleanup: {}", events());
                assert_eq!(events(), "start A,cleanup begin A");
                gate.notify_one();
                tokio::time::timeout(std::time::Duration::from_secs(2), task).await.unwrap().unwrap();
                settle().await;
                if dispose_owner {
                    assert_eq!(events(), "start A,cleanup begin A,cleanup end A");
                } else {
                    assert!(
                        events().find("cleanup end A").unwrap() < events().find("provider disposed").unwrap(),
                        "{}",
                        events()
                    );
                    assert!(events().contains("start B"), "{}", events());
                }
            }
        })
        .await;
}

#[tokio::test]
async fn with_service_failed_callback_cleans_before_next_provider() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let lua = k.lua();
            let gate = std::rc::Rc::new(tokio::sync::Notify::new());
            let wait = gate.clone();
            lua.globals()
                .set(
                    "wait_for_cleanup",
                    lua.create_async_function(move |_, ()| {
                        let wait = wait.clone();
                        async move {
                            wait.notified().await;
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals().set("root", mare_kernel::root_ctx(&k).unwrap()).unwrap();
            lua.load(
                r#"
            events = {}
            root:with_service("rapid", function(service, scope)
                local name = service.name
                table.insert(events, "start " .. name)
                if name == "B" then
                    scope:on_dispose(function()
                        table.insert(events, "cleanup begin B")
                        wait_for_cleanup()
                        table.insert(events, "cleanup end B")
                    end)
                    error("failed registration")
                end
            end)
            root:provide("rapid", { name = "B" })
            root:provide("rapid", { name = "C" })
        "#,
            )
            .exec()
            .unwrap();
            settle().await;
            let events = || lua.load("return table.concat(events, ',')").eval::<String>().unwrap();
            assert_eq!(events(), "start B,cleanup begin B");
            gate.notify_one();
            settle().await;
            assert_eq!(events(), "start B,cleanup begin B,cleanup end B,start C");
        })
        .await;
}

#[tokio::test]
async fn with_service_returns_to_original_provider_after_cleanup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let lua = k.lua();
            let gate = std::rc::Rc::new(tokio::sync::Notify::new());
            let wait = gate.clone();
            lua.globals()
                .set(
                    "wait_for_cleanup",
                    lua.create_async_function(move |_, ()| {
                        let wait = wait.clone();
                        async move {
                            wait.notified().await;
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            let b = mare_kernel::root_ctx(&k).unwrap();
            let b_id = b.borrow::<mare_kernel::Ctx>().unwrap().id;
            lua.globals().set("b", b).unwrap();
            lua.globals().set("a", mare_kernel::root_ctx(&k).unwrap()).unwrap();
            lua.load(
                r#"
            events = {}
            a:provide("rapid", { name = "A" })
            a:with_service("rapid", function(service, scope)
                table.insert(events, "start " .. service.name)
                scope:on_dispose(function()
                    table.insert(events, "cleanup begin")
                    wait_for_cleanup()
                    table.insert(events, "cleanup end")
                end)
            end)
            b:provide("rapid", { name = "B" })
        "#,
            )
            .exec()
            .unwrap();
            settle().await;
            k.dispose_ctx(b_id).await;
            let events = || lua.load("return table.concat(events, ',')").eval::<String>().unwrap();
            assert_eq!(events(), "start A,cleanup begin");
            gate.notify_one();
            settle().await;
            assert_eq!(events(), "start A,cleanup begin,cleanup end,start A");
        })
        .await;
}

#[tokio::test]
async fn service_contract_rejects_invalid_replacements_before_notifying_watchers() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let schema = src(
                "schema",
                r#"return { name = "schema", contracts = {
          example = { required = { "run" }, optional = { "extra" } }
        } }"#,
            );
            let old = src_at(
                "old",
                Origin::Builtin,
                r#"return { name = "old", provide = { "example" }, apply = function(ctx)
          ctx:provide("example", { run = function() return "old" end })
        end }"#,
            );
            let candidate = src(
                "candidate",
                r#"return { name = "candidate", provide = { "example" }, apply = function(ctx)
          mare._contract_ctx = ctx
          ctx:with_service("example", function() mare._contract_watch = (mare._contract_watch or 0) + 1 end)
        end }"#,
            );
            k.set_defs(vec![k.load_def(&schema).unwrap(), k.load_def(&old).unwrap(), k.load_def(&candidate).unwrap()]);
            k.start().await.unwrap();
            let (missing, missing_error, bad_optional, optional_error, old_value, watched): (bool, String, bool, String, String, i64) = k
                .lua()
                .load(
                    r#"
          local a, ae = pcall(function() mare._contract_ctx:provide("example", {}) end)
          local b, be = pcall(function() mare._contract_ctx:provide("example", { run = function() end, extra = false }) end)
          return a, tostring(ae), b, tostring(be), mare._contract_ctx:service("example").run(), mare._contract_watch
        "#,
                )
                .eval()
                .unwrap();
            assert!(!missing && !bad_optional);
            assert!(missing_error.contains("requires method `run`") && optional_error.contains("optional method `extra`"));
            assert_eq!(old_value, "old");
            assert_eq!(watched, 1, "rejected registrations must not notify watchers");
            let problems = k.problems().join("\n");
            assert!(problems.contains("optional method `extra`"), "latest rejection remains visible: {problems}");
            let result: (bool, String) = k
                .lua()
                .load(
                    r#"
          local ok = pcall(function() mare._contract_ctx:provide("example", setmetatable({}, {
            __index = function(_, name)
              assert(mare._contract_ctx:service("example")) -- re-enter the kernel while indexing
              if name == "run" then return function() return "new" end end
            end
          })) end)
          return ok, mare._contract_ctx:service("example").run()
        "#,
                )
                .eval()
                .unwrap();
            assert_eq!(result, (true, "new".into()), "__index methods satisfy the contract");
            assert!(!k.problems().iter().any(|p| p.contains("service contract `example`")), "success clears the stale diagnostic");
        })
        .await
}

#[test]
fn service_contract_declarations_are_strict() {
    let k = kernel();
    for code in [
        r#"return { name = "bad", contracts = { x = { required = "run" } } }"#,
        r#"return { name = "bad", contracts = { x = { required = { [2] = "run" } } } }"#,
        r#"return { name = "bad", contracts = { x = { required = { "run" }, optional = { "run" } } } }"#,
        r#"return { name = "bad", contracts = { x = { requred = { "run" } } } }"#,
    ] {
        let err = k.load_def(&src("bad", code)).err();
        assert!(err.is_some(), "must reject invalid contract: {code}");
    }
}

#[test]
fn builtin_llm_contract_covers_session_resume_fallbacks() {
    let lua = mlua::Lua::new();
    let contracts = lua.load(lua::service_contracts_lua().as_ref()).eval::<mlua::Table>().unwrap();
    let llm: mlua::Table = contracts.get("llm").unwrap();
    let required: mlua::Table = llm.get("required").unwrap();
    let methods: std::collections::HashSet<String> = required.sequence_values().map(Result::unwrap).collect();
    for method in ["_restore_snapshot", "reset_session_model", "reset_session_effort"] {
        assert!(methods.contains(method), "llm service contract must require {method}; found {methods:?}");
    }
}

#[tokio::test]
async fn shutdown_drains_spawned_coroutine_close_before_releasing_its_scope() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    tokio::task::LocalSet::new()
        .run_until(async {
          for inherited in [false, true] {
            let owner = tempfile::tempdir().unwrap();
            let directory = owner.path().join("fixture");
            std::fs::create_dir(&directory).unwrap();
            let marker = directory.join("closed-scope");
            let closed = Arc::new(AtomicBool::new(false));
            let k = kernel();
            let mare: mlua::Table = k.lua().globals().get("mare").unwrap();
            let (entered, entry) = tokio::sync::oneshot::channel();
            let entered = std::cell::RefCell::new(Some(entered));
            mare.set(
                "_entered",
                k.lua()
                    .create_function(move |_, ()| {
                        entered.borrow_mut().take().unwrap().send(()).unwrap();
                        Ok(())
                    })
                    .unwrap(),
            )
            .unwrap();
            let observed = closed.clone();
            let restored = marker.clone();
            mare.set(
                "_closed",
                k.lua()
                    .create_function(move |lua, ()| {
                        let current = mare_shared::exec_ctx::current(lua);
                        assert_eq!(current.is_some(), inherited, "close must retain its execution context");
                        if let Some(current) = current {
                            assert_eq!(current.get::<String>("scope_marker")?, "owned-close-scope");
                        }
                        std::fs::create_dir_all(&restored).map_err(mlua::Error::external)?;
                        observed.store(true, Ordering::Release);
                        Ok(())
                    })
                    .unwrap(),
            )
            .unwrap();
            mare.set(
                "_park",
                k.lua()
                    .create_async_function(|_, ()| async { std::future::pending::<mlua::Result<()>>().await })
                    .unwrap(),
            )
            .unwrap();
            let def = k
                .load_def(&src(
                    "close-scope",
                    r#"return {
            name = "close-scope", apply = function(ctx)
                mare._launch = function()
                    ctx:spawn(function()
                        local scope <close> = setmetatable({}, {__close = function() mare._closed() end})
                        mare._entered()
                        mare._park()
                    end)
                end
            end,
        }"#,
                ))
                .unwrap();
            k.set_defs(vec![def]);
            k.start().await.unwrap();
            let launch: mlua::Function = mare.get("_launch").unwrap();
            if inherited {
                let context = k.lua().create_table().unwrap();
                context.set("scope_marker", "owned-close-scope").unwrap();
                mare_shared::exec_ctx::run_in(k.lua(), context, launch, mlua::MultiValue::new()).await.unwrap();
            } else {
                launch.call::<()>(()).unwrap();
            }
            entry.await.unwrap();
            k.shutdown().await;
            let closed_at_shutdown = closed.load(Ordering::Acquire);
            std::fs::remove_dir_all(&directory).unwrap();
            tokio::task::yield_now().await;
            let recreated_after_shutdown = marker.exists();
            if directory.exists() {
                std::fs::remove_dir_all(&directory).unwrap();
            }
            assert!(
                closed_at_shutdown,
                "shutdown returned before coroutine __close (inherited={inherited}); recreated scope after removal: {recreated_after_shutdown}"
            );
            assert!(!recreated_after_shutdown, "cancelled coroutine recreated its released scope");
            owner.close().unwrap();
          }
        })
        .await;
}

#[tokio::test]
async fn reliable_tap_failure_is_independent_and_never_silent() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (slow_tx, mut slow_rx) = tokio::sync::mpsc::channel(1);
            let (fast_tx, mut fast_rx) = tokio::sync::mpsc::channel(8);
            let wants = std::sync::Arc::new(|_: &str| Some(true));
            let mut slow_failure = k.add_reliable_tap(slow_tx, 1024, 512, wants.clone());
            let fast_failure = k.add_reliable_tap(fast_tx, 1024, 512, wants);
            k.emit_json("agent/message", serde_json::json!({"n": 1})).await;
            k.emit_json("agent/message", serde_json::json!({"n": 2})).await;
            slow_failure.changed().await.unwrap();
            assert!(slow_failure.borrow().is_some());
            assert!(fast_failure.borrow().is_none());
            assert_eq!(slow_rx.recv().await.unwrap().event.payload["n"], 1);
            assert!(slow_rx.recv().await.is_none());
            assert_eq!(fast_rx.recv().await.unwrap().event.payload["n"], 1);
            assert_eq!(fast_rx.recv().await.unwrap().event.payload["n"], 2);
            k.emit_local(
                "provider/request",
                mlua::MultiValue::from_vec(vec![
                    mare_shared::lua::json_to_lua(k.lua(), &serde_json::json!({"secret": "x"})).unwrap(),
                ]),
            )
            .await;
            assert!(fast_rx.try_recv().is_err());
        })
        .await;
}

#[tokio::test]
async fn reliable_tap_rejects_oversized_items_and_releases_budget() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let mut failure = k.add_reliable_tap(tx, 128, 64, std::sync::Arc::new(|_| Some(true)));
            k.emit_json("x", serde_json::json!("123456789")).await;
            let held = rx.recv().await.unwrap();
            k.emit_json("x", serde_json::json!("123456789")).await;
            drop(held);
            drop(rx.recv().await.unwrap());
            assert!(failure.borrow().is_none());
            k.emit_json("x", serde_json::json!("a".repeat(80))).await;
            failure.changed().await.unwrap();
            assert!(failure.borrow().as_deref().unwrap().contains("budget"));
            assert!(rx.recv().await.is_none());
        })
        .await;
}

#[tokio::test]
async fn reliable_tap_conversion_failure_ends_only_that_subscription() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (tx, mut rx) = tokio::sync::mpsc::channel(2);
            let mut failure =
                k.add_reliable_tap(tx, 128, 128, std::sync::Arc::new(|e| (e == "selected").then_some(true)));
            let function = k.lua().create_function(|_, ()| Ok(())).unwrap();
            k.emit("selected", mlua::MultiValue::from_vec(vec![mlua::Value::Function(function)])).await;
            tokio::time::timeout(std::time::Duration::from_secs(1), failure.changed()).await.unwrap().unwrap();
            assert!(failure.borrow().as_deref().unwrap().contains("conversion"));
            assert!(rx.recv().await.is_none());
        })
        .await;
}

#[tokio::test]
async fn reliable_tap_captures_the_filter_at_admission() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use std::sync::atomic::{AtomicBool, Ordering};
            let k = kernel();
            let selected = std::sync::Arc::new(AtomicBool::new(true));
            let filter = selected.clone();
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            let _failure =
                k.add_reliable_tap(tx, 4096, 4096, std::sync::Arc::new(move |_| Some(filter.load(Ordering::SeqCst))));
            k.emit_json("test/event", serde_json::json!({"n": 1})).await;
            selected.store(false, Ordering::SeqCst);
            k.emit_json("test/event", serde_json::json!({"n": 2})).await;
            assert!(rx.recv().await.unwrap().selected);
            assert!(!rx.recv().await.unwrap().selected);
        })
        .await;
}

#[tokio::test]
async fn headless_tap_waits_for_required_events_and_orders_lagged_markers() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let _tap = k.add_headless_tap(
                tx,
                std::sync::Arc::new(|name| {
                    Some(mare_kernel::HeadlessSelection { selected: true, required: name == "required" })
                }),
            );
            k.emit_json("best-effort", serde_json::json!({"n": 1})).await;
            k.emit_json("best-effort", serde_json::json!({"n": 2})).await;

            let k2 = k.clone();
            let mut required = tokio::task::spawn_local(async move {
                k2.emit_json("required", serde_json::json!({"n": 3})).await;
            });
            assert!(tokio::time::timeout(std::time::Duration::from_millis(10), &mut required).await.is_err());

            let first = rx.recv().await.unwrap();
            let mare_kernel::HeadlessRecord::Event(first) = first.record else { panic!("expected event") };
            assert_eq!(first.payload["n"], 1);
            let marker = rx.recv().await.unwrap();
            assert!(marker.selected);
            let mare_kernel::HeadlessRecord::Lagged { skipped } = marker.record else { panic!("expected lagged") };
            assert_eq!(skipped, 1);
            let last = rx.recv().await.unwrap();
            let mare_kernel::HeadlessRecord::Event(last) = last.record else { panic!("expected required event") };
            assert_eq!(last.name, "required");
            assert_eq!(last.payload["n"], 3);
            required.await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn headless_tap_flushes_trailing_lagged_and_accepts_large_required_records() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let tap = k.add_headless_tap(
                tx,
                std::sync::Arc::new(|name| {
                    Some(mare_kernel::HeadlessSelection { selected: true, required: name == "required" })
                }),
            );
            k.emit_json("best-effort", serde_json::json!({"n": 1})).await;
            k.emit_json("best-effort", serde_json::json!({"n": 2})).await;
            let first = rx.recv().await.unwrap();
            assert!(matches!(first.record, mare_kernel::HeadlessRecord::Event(_)));
            tap.flush_lagged().await.unwrap();
            let marker = rx.recv().await.unwrap();
            let mare_kernel::HeadlessRecord::Lagged { skipped } = marker.record else { panic!("expected lagged") };
            assert_eq!(skipped, 1);

            let large = "x".repeat(64 * 1024 * 1024 + 1);
            k.emit_json("required", serde_json::json!({"text": large})).await;
            let event = rx.recv().await.unwrap();
            let mare_kernel::HeadlessRecord::Event(event) = event.record else { panic!("expected event") };
            assert_eq!(event.payload["text"].as_str().unwrap().len(), 64 * 1024 * 1024 + 1);
        })
        .await;
}

#[tokio::test]
async fn local_channels_keep_process_values_out_of_remote_listeners_and_taps() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let def = k
                .load_def(&src(
                    "channels",
                    r#"return { name = "channels", apply = function(ctx)
            mare._local_count, mare._public_count = 0, 0
            ctx:on_local("extension/shared", function(value)
                assert(type(value.callback) == "function")
                mare._local_count = mare._local_count + 1
            end)
            ctx:on("extension/shared", function() mare._public_count = mare._public_count + 1 end)
            ctx:emit_local("extension/shared", { callback = function() end })
        end }"#,
                ))
                .unwrap();
            k.set_defs(vec![def]);
            k.start().await.unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            let failure = k.add_reliable_tap(tx, 4096, 4096, std::sync::Arc::new(|_| Some(true)));
            let value = k.lua().create_table().unwrap();
            value.set("callback", k.lua().create_function(|_, ()| Ok(())).unwrap()).unwrap();
            k.emit_local("extension/shared", mlua::MultiValue::from_vec(vec![mlua::Value::Table(value)])).await;
            assert!(rx.try_recv().is_err());
            assert!(failure.borrow().is_none());
            k.emit_json("extension/shared", serde_json::json!({"public":true})).await;
            assert_eq!(rx.recv().await.unwrap().event.payload, serde_json::json!({"public":true}));
            let counts: (i64, i64) = k.lua().load("return mare._local_count, mare._public_count").eval().unwrap();
            assert_eq!(counts, (2, 1));
        })
        .await;
}

#[tokio::test]
async fn hook_lifecycle_events_cover_all_dispatch_modes_and_skip_local_channels() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let def = k
                .load_def(&src(
                    "hook_probe",
                    r#"return { name = "hook_probe", apply = function(ctx)
            ctx:on("test/emit-ok", function() end)
            ctx:on("test/emit-err", function() error("boom") end)
            ctx:on("test/bail", function() return { handled = true } end)
            ctx:on("test/waterfall", function(v) return v end)
            ctx:on("test/policy-deny", function() return { decision = "deny", reason = "nope" } end)
            ctx:on("test/rewrite", function(c) return c.arguments end)
            ctx:on_local("test/local", function() end)
        end }"#,
                ))
                .unwrap();
            k.set_defs(vec![def]);
            k.start().await.unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(128);
            let failure = k.add_reliable_tap(
                tx,
                1 << 20,
                1 << 20,
                std::sync::Arc::new(|e| matches!(e, "hook/start" | "hook/end").then_some(true)),
            );

            k.emit_json("test/emit-ok", serde_json::json!({})).await;
            k.emit_json("test/emit-err", serde_json::json!({})).await;
            let _ = k.bail_json("test/bail", serde_json::json!({})).await;
            let _ = k.waterfall("test/waterfall", mlua::Value::Integer(1), mlua::MultiValue::new()).await;
            let _ = k.policy("test/policy-deny", mlua::MultiValue::new()).await.unwrap();
            let call = k.lua().create_table().unwrap();
            call.set("arguments", k.lua().create_table().unwrap()).unwrap();
            let _ = k.rewrite("test/rewrite", call).await.unwrap();
            k.emit_local("test/local", mlua::MultiValue::new()).await;
            assert!(failure.borrow().is_none());

            let mut events = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                mare_protocol::events::validate_builtin(&ev.event.name, &ev.event.payload)
                    .unwrap_or_else(|e| panic!("{}: {e}: {}", ev.event.name, ev.event.payload));
                events.push(ev.event);
            }
            assert!(
                !events.iter().any(|e| e.payload["event"] == "test/local"),
                "local-only channel must not emit public hook lifecycle events: {events:?}"
            );
            assert_eq!(events.len() % 2, 0, "hook events must be paired: {events:?}");
            let (chunks, _) = events.as_chunks::<2>();
            let pairs: Vec<_> = chunks
                .iter()
                .map(|pair| {
                    assert_eq!(pair[0].name, "hook/start");
                    assert_eq!(pair[1].name, "hook/end");
                    assert_eq!(pair[0].payload["id"], pair[1].payload["id"]);
                    assert_eq!(pair[0].payload["event"], pair[1].payload["event"]);
                    assert_eq!(pair[0].payload["plugin"], "hook_probe");
                    (
                        pair[1].payload["event"].as_str().unwrap().to_string(),
                        pair[1].payload["mode"].as_str().unwrap().to_string(),
                        pair[1].payload["status"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            assert_eq!(
                pairs,
                vec![
                    ("test/emit-ok".into(), "emit".into(), "completed".into()),
                    ("test/emit-err".into(), "emit".into(), "error".into()),
                    ("test/bail".into(), "bail".into(), "bailed".into()),
                    ("test/waterfall".into(), "waterfall".into(), "completed".into()),
                    ("test/policy-deny".into(), "policy".into(), "denied".into()),
                    ("test/rewrite".into(), "rewrite".into(), "completed".into()),
                ]
            );
        })
        .await;
}
