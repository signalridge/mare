//! `mare_lib.follow`: an optional service read on each call. The getter reads the active provider
//! (`ctx:get`), so a read in the follower's own `apply` already sees a provider that is up. A
//! follower fiber would only start one job hop later (cordis-lua fiber.lua `_reload`, deviations.md
//! D1); that lost the session's approval policy on a targeted reload (audit A2). Ports cordis
//! packages/core/tests/reflect.spec.ts:40-44 (`get` gives the provided value, nothing otherwise)
//! and replace.spec.ts:120-141 (`ctx.get` in `apply` reads the current, then the replacing value).

use super::{host, write_plugin};
use crate::common::*;

/// Each apply provides `fx` with the next id.
const PROVIDER: &str = r#"return { name = "fx-provider", provide = { "fx" }, apply = function(ctx)
  mare._fx_n = (mare._fx_n or 0) + 1
  local id = mare._fx_n
  local Fx = require("cordis").class("Fx", mare.Service)
  function Fx:constructor(c)
    Fx.super.constructor(self, c, "fx", { contract = { methods = {
      id = { doc = "id", expose = "lua", params = { type = "object", properties = {}, additionalProperties = false }, order = {} },
    } } })
  end
  function Fx:id() return id end
  ctx:plugin(Fx)
end }"#;

/// Reads `fx` in its own apply (0 = not seen) and keeps each apply's getter.
const FOLLOWER: &str = r#"return { name = "fx-follower", apply = function(ctx)
  local get = require("mare_lib").follow(ctx, "fx")
  local now = get()
  mare._fx_seen = mare._fx_seen or {}
  mare._fx_seen[#mare._fx_seen + 1] = now and now:id() or 0
  mare._fx_getters = mare._fx_getters or {}
  mare._fx_getters[#mare._fx_getters + 1] = get
end }"#;

/// A targeted reload of the follower, the provider up: the read in its apply sees it.
#[tokio::test]
async fn a_follower_reads_a_provider_that_is_up_in_its_own_apply() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "fx-provider", PROVIDER);
        write_plugin(&env, "fx-follower", FOLLOWER);
        let h = host(&env).await;
        let seen: Vec<i64> = eval(
            &h,
            r#"local kernel = C.cordis:get("kernel")
               kernel:reload("fx-follower")
               kernel:reload_barrier()
               return mare._fx_seen"#,
        )
        .await;
        h.shutdown().await;
        // the startup read is not asserted: nothing orders the two plugins' start
        assert_eq!(seen.last(), Some(&1), "the read in the reloaded apply: {seen:?}");
    })
    .await
}

/// The getter reads the provider that is current (a reloaded provider: the new one), returns nil
/// when the provider goes away, and a getter handed out by an apply that has since been unloaded
/// reads nothing.
#[tokio::test]
async fn a_follower_reads_the_current_provider_and_ends_with_its_plugin() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "fx-provider", PROVIDER);
        write_plugin(&env, "fx-follower", FOLLOWER);
        let h = host(&env).await;
        let (replaced, stale_gone, current): (i64, bool, i64) = eval(
            &h,
            r#"local kernel = C.cordis:get("kernel")
               kernel:reload("fx-provider")
               kernel:reload_barrier()
               local first = mare._fx_getters[1]
               local replaced = first() and first():id() or 0
               kernel:reload("fx-follower")
               kernel:reload_barrier()
               local latest = mare._fx_getters[#mare._fx_getters]()
               return replaced, first() == nil, latest and latest:id() or 0"#,
        )
        .await;
        assert_eq!((replaced, stale_gone, current), (2, true, 2));
        unload_plugin(&h.kernel, "fx-provider").await;
        let after_provider_gone: bool = eval(&h, "return mare._fx_getters[#mare._fx_getters]() == nil").await;
        h.shutdown().await;
        assert!(after_provider_gone, "getter must return nil once the provider goes away");
    })
    .await
}

const BUSY_COMPACT: &str = r#"return {
  name = "test-compact",
  inject = { "agent" },
  provide = { "compact" },
  apply = function(ctx)
    require("mare_lib").service(ctx, "compact", {
      run = function() return true end,
      abort = function() end,
      register_stage = function() end,
      measure = function() return 0 end,
      busy = function() return true end,
    })
  end,
}"#;

const CONTINUE_ON_COMPACT: &str = r#"return {
  name = "continue-on-compact",
  inject = { "compact" },
  apply = function(ctx)
    if mare._check_after_reload then
      mare._continue_res = ctx:get("agent"):continue()
    end
  end,
}"#;

/// Product-level regression (inventory item 3): after a targeted reload of `agent`, while
/// `compact:busy()` is true, `agent` reads the active `compact` provider through `mare_lib.follow`
/// without waiting a job hop and refuses admission.
#[tokio::test]
async fn agent_reload_refuses_admission_while_compact_is_busy() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "test-compact", BUSY_COMPACT);
        write_plugin(&env, "continue-on-compact", CONTINUE_ON_COMPACT);
        let h = env
            .host()
            .faux(serde_json::json!([]))
            .config(serde_json::json!({ "plugins": { "compact": { "enabled": false } } }))
            .user_plugins()
            .no_session()
            .build()
            .await;
        expose(&h);
        let err: Option<String> = eval(
            &h,
            r#"mare._check_after_reload = true
               local kernel = C.cordis:get("kernel")
               kernel:reload("agent")
               kernel:reload_barrier()
               local r = mare._continue_res or {}
               return r.error"#,
        )
        .await;
        h.shutdown().await;
        assert_eq!(err.as_deref(), Some("compaction in progress; retry"));
    })
    .await
}
