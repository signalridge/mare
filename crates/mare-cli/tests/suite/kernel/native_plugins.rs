//! A definition with `cordis = true` is a native Cordis component (CK-3 migration switch): its
//! `apply` gets the cordis ctx itself, not the compat layer, while the host wiring (owner, module
//! dir, active set) stays. Tree mode only (`MARE_CORDIS_TREE=1`, `just ck2-tests`).

use crate::common::*;
use std::sync::Arc;

fn write_plugin(env: &TestEnv, name: &str, src: &str) -> std::path::PathBuf {
    let dir = env.home.path().join("config/plugins");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.lua"));
    std::fs::write(&path, src).unwrap();
    path
}

async fn host(env: &TestEnv) -> Arc<mare_host::Host> {
    let b = env.host().user_plugins().no_session();
    let h = mare_host::Host::new(b.opts).await.unwrap();
    expose(&h);
    h
}

/// A native provider: a mare.Service whose `add` is an effect of the caller's fiber.
const COUNTER: &str = r#"return { name = "counter", cordis = true, provide = { "counter" },
  config_schema = { greeting = { type = "string", default = "hi" } },
  contracts = { counter = { methods = {
    add = { doc = "add an item owned by the caller", expose = "lua",
      params = { type = "object", properties = { item = { type = "string" } }, required = { "item" },
        additionalProperties = false }, order = { "item" } },
    list = { doc = "items", expose = "lua",
      params = { type = "object", properties = {}, additionalProperties = false }, order = {} },
  } } },
  apply = function(ctx, config)
    local cordis = require("cordis")
    -- the compat layer would hand an old-style table with `on_dispose`; a native ctx has none
    local has_old = pcall(function() return ctx.on_dispose end)
    mare._counter_native = not has_old and type(ctx.effect) == "function"
    mare._counter_greeting = config.greeting
    local items = {}
    local Counter = cordis.class("Counter", mare.Service)
    function Counter:constructor(c)
      Counter.super.constructor(self, c, "counter")
    end
    function Counter:add(item)
      self.ctx:effect(function()
        items[item] = true
        return function() items[item] = nil end
      end, "counter item")
    end
    function Counter:list()
      local out = {}
      for k in pairs(items) do out[#out + 1] = k end
      table.sort(out)
      return out
    end
    Counter.new(ctx)
  end }"#;

/// A native consumer: declares `inject`, registers through the service, cleans up with an effect.
const USER: &str = r#"return { name = "user", cordis = true, inject = { "counter" },
  apply = function(ctx)
    ctx.counter:add("from-user")
    ctx:effect(function() return function() mare._user_cleaned = true end end, "user cleanup")
  end }"#;

#[tokio::test]
#[ignore = "tree mode: MARE_CORDIS_TREE=1 (just ck2-tests)"]
async fn a_native_definition_gets_the_cordis_ctx_and_its_registrations_are_its_own_effects() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "counter", COUNTER);
        let user = write_plugin(&env, "user", USER);
        let h = host(&env).await;
        let problems = h.kernel.problems().join("\n");
        let (native, greeting): (Option<bool>, Option<String>) =
            eval(&h, "return mare._counter_native, mare._counter_greeting").await;
        let (native, greeting) = (native.unwrap_or(false), greeting.unwrap_or_default());
        assert!(native, "apply got the compat layer, not the cordis ctx: {problems}");
        assert_eq!(greeting, "hi", "config reaches a native apply");
        let svc = h
            .service_table("counter")
            .unwrap_or_else(|| panic!("the native provider's service is not up: {}", h.kernel.problems().join("\n")));
        global(&h, "COUNTER", svc);
        let items: Vec<String> = eval(&h, "return COUNTER:list()").await;
        assert_eq!(items, vec!["from-user".to_string()], "the native consumer registered through inject");

        // the consumer goes away: what it registered goes with its fiber, and its own cleanup runs
        std::fs::remove_file(&user).unwrap();
        h.reload_all().await.unwrap();
        let (items, cleaned): (Vec<String>, bool) = eval(&h, "return COUNTER:list(), mare._user_cleaned == true").await;
        h.shutdown().await;
        assert!(items.is_empty(), "the consumer's registration outlived its fiber: {items:?}");
        assert!(cleaned, "the consumer's effect cleanup ran");
    })
    .await
}

/// An optional service, the upstream way (Cordis has no optional inject: every `inject` name is
/// required, packages/core/src/registry.ts:11): the work that needs it runs in a follower fiber,
/// `ctx:inject({ name }, fn)`, which starts when the service appears and is cleaned up with it.
const WATCHER: &str = r#"return { name = "watcher", cordis = true,
  apply = function(ctx)
    mare._watcher_applied = true
    ctx:inject({ "counter" }, function(sub)
      mare._follower_runs = (mare._follower_runs or 0) + 1
      sub.counter:add("from-follower")
    end)
  end }"#;

#[tokio::test]
#[ignore = "tree mode: MARE_CORDIS_TREE=1 (just ck2-tests)"]
async fn a_native_follower_fiber_runs_when_an_optional_service_appears() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "watcher", WATCHER);
        let h = host(&env).await;
        let (applied, runs): (Option<bool>, Option<i64>) =
            eval(&h, "return mare._watcher_applied, mare._follower_runs").await;
        assert_eq!(
            (applied, runs),
            (Some(true), None),
            "the plugin starts without the service; the follower waits: {}",
            h.kernel.problems().join("\n")
        );

        let counter = write_plugin(&env, "counter", COUNTER);
        h.reload_all().await.unwrap();
        let svc = h.service_table("counter").unwrap_or_else(|| panic!("{}", h.kernel.problems().join("\n")));
        global(&h, "COUNTER", svc);
        let (runs, items): (Option<i64>, Vec<String>) = eval(&h, "return mare._follower_runs, COUNTER:list()").await;
        assert_eq!(runs, Some(1), "the follower runs once the service appears");
        assert_eq!(items, vec!["from-follower".to_string()]);

        // the service goes: the follower is cleaned up, the plugin itself stays
        std::fs::remove_file(&counter).unwrap();
        h.reload_all().await.unwrap();
        let gone = h.service_table("counter").is_none();
        h.shutdown().await;
        assert!(gone, "the provider was removed");
    })
    .await
}

/// A native listener (`ctx:on`) hears an emit made on the cordis side. Until CK-E, events still
/// dispatch through the Rust engine, so a native listener hears only cordis-side emits (an
/// `ctx:emit` of a legacy plugin or the host does not reach it); this pins the cordis path only.
const EARS: &str = r#"return { name = "ears", cordis = true,
  apply = function(ctx)
    ctx:on("probe/native", function(v) mare._heard = v end)
    mare._emit_native = function(v) ctx:emit("probe/native", v) end
  end }"#;

#[tokio::test]
#[ignore = "tree mode: MARE_CORDIS_TREE=1 (just ck2-tests)"]
async fn a_native_listener_hears_a_cordis_side_emit() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "ears", EARS);
        let h = host(&env).await;
        let heard: Option<String> = eval(&h, "mare._emit_native('hello'); return mare._heard").await;
        h.shutdown().await;
        assert_eq!(heard.as_deref(), Some("hello"), "{}", "the native listener did not hear the cordis emit");
    })
    .await
}
