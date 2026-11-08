//! Plugin kernel lifecycle: everything registered through a ctx is reclaimed on dispose,
//! services shadow and un-shadow, reload re-applies dependents, cycles are rejected.

use mare_kernel::{Kernel, Origin, PluginSource};
use mare_plugin::{self as lua, Env, Mode};
use mare_shared::ui::UiShared;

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
    Kernel::new(l, Default::default()).unwrap()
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
