//! CK-2 semantics ported from Cordis (upstream specs via cordis-lua, which keeps their file:line),
//! dsh's vendored Cordis hardening (deepseek-harness vendor/README.md V6, V25;
//! packages/extensions/tool-cordis/tests/cordis-lifecycle.spec.ts) and the fidelity review
//! (review/ck/fidelity-decisions.md B1-4, B2-1). Public paths only, as in ck2_semantics.rs.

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

fn problems(h: &mare_host::Host) -> String {
    h.kernel.problems().join("\n")
}

macro_rules! echo_provider {
    ($who:literal) => {
        concat!(
            r#"return { name = "echo", provide = { "echo" }, apply = function(ctx)
  mare._seq = mare._seq or {}
  ctx:provide("echo", { who = function() return ""#,
            $who,
            r#"" end }, { contract = { methods = { who = { doc = "who", expose = "lua",
    params = { type = "object", properties = {}, additionalProperties = false }, order = {} } } } })
  ctx:on_dispose(function() table.insert(mare._seq, "provider") end)
end }"#
        )
    };
}

const DEPENDENT: &str = r#"return { name = "dependent", inject = { "echo" }, apply = function(ctx)
  mare._seq = mare._seq or {}
  mare._applied = (mare._applied or 0) + 1
  mare._saw = ctx.echo:who()
  ctx:on_dispose(function() table.insert(mare._seq, "dependent") end)
end }"#;

/// The provider is replaced (its file changes): the dependent is disposed before the provider,
/// then started again on the new provider — never left on the old one. Cordis
/// packages/core/tests/service.spec.ts:190, :202 (cordis-lua test/core/service_spec.lua:186, :199).
#[tokio::test]
async fn a_replaced_provider_disposes_its_dependents_first_and_restarts_them_on_the_new_one() {
    local(async {
        let env = TestEnv::new().await;
        let provider = write_plugin(&env, "echo", echo_provider!("one"));
        write_plugin(&env, "dependent", DEPENDENT);
        let h = host(&env).await;
        let before: String = eval(&h, "return mare._saw").await;
        assert_eq!(before, "one", "{}", problems(&h));
        std::fs::write(&provider, echo_provider!("two")).unwrap();
        h.reload_all().await.unwrap();
        let (seq, saw, applied): (Vec<String>, String, i64) =
            eval(&h, "return mare._seq, mare._saw, mare._applied").await;
        h.shutdown().await;
        assert_eq!(seq.first().map(String::as_str), Some("dependent"), "dependents go first: {seq:?}");
        assert!(seq.contains(&"provider".to_string()), "{seq:?}");
        assert_eq!((saw.as_str(), applied), ("two", 2), "the dependent restarts on the new provider");
    })
    .await
}

/// The provider goes away: the dependent is disposed (its cleanup runs), it is not a failure, and
/// it starts again when a provider comes back. Cordis service.spec.ts:7 "pending inject"
/// (cordis-lua service_spec.lua:11); dsh V6 "drain effects attached while pending".
#[tokio::test]
#[ignore = "CK-2: missing inject is PENDING (loader + fiber state)"]
async fn a_dependent_waits_when_its_provider_goes_and_returns_with_it() {
    local(async {
        let env = TestEnv::new().await;
        let provider = write_plugin(&env, "echo", echo_provider!("one"));
        write_plugin(&env, "dependent", DEPENDENT);
        let h = host(&env).await;
        std::fs::remove_file(&provider).unwrap();
        h.reload_all().await.unwrap();
        let seq: Vec<String> = eval(&h, "return mare._seq").await;
        assert!(seq.contains(&"dependent".to_string()), "the dependent's cleanup ran: {seq:?}");
        assert!(!problems(&h).contains("failed"), "waiting is not a failure: {}", problems(&h));
        std::fs::write(&provider, echo_provider!("back")).unwrap();
        h.reload_all().await.unwrap();
        let saw: String = eval(&h, "return mare._saw").await;
        h.shutdown().await;
        assert_eq!(saw, "back", "it starts again with the returned provider");
    })
    .await
}

const LATE_REGISTRAR: &str = r#"return { name = "late-reg", apply = function(ctx)
  ctx:on_dispose(function()
    pcall(ctx.on, ctx, "probe/late", function() mare._late_ran = true end)
  end)
end }"#;

/// A registration made from a cleanup, while the plugin unloads, must not escape the unload: the
/// listener never runs afterwards. dsh vendor/README.md V6 ("Effect creation is rejected while
/// the owner is UNLOADING"), packages/extensions/tool-cordis/tests/cordis-lifecycle.spec.ts:98;
/// cordis-lua docs/deviations.md F2.
#[tokio::test]
async fn a_registration_made_during_unload_does_not_outlive_the_plugin() {
    local(async {
        let env = TestEnv::new().await;
        let f = write_plugin(&env, "late-reg", LATE_REGISTRAR);
        let h = host(&env).await;
        std::fs::remove_file(&f).unwrap();
        h.reload_all().await.unwrap();
        exec(&h, r#"C:emit("probe/late")"#).await;
        let ran: bool = eval(&h, "return mare._late_ran == true").await;
        h.shutdown().await;
        assert!(!ran, "a listener registered during unload survived it");
    })
    .await
}

const SLOW_CLEANUP: &str = r#"return { name = "slow-cleanup", apply = function(ctx)
  ctx:on_dispose(function() mare.task.sleep(50); mare._cleaned = true end)
end }"#;

/// Turning a plugin off waits for its (asynchronous) cleanup before the reload reports done.
/// dsh vendor/README.md V25 ("disabled-entry updates await disposal").
#[tokio::test]
async fn turning_a_plugin_off_waits_for_its_cleanup() {
    local(async {
        let env = TestEnv::new().await;
        let f = write_plugin(&env, "slow-cleanup", SLOW_CLEANUP);
        let h = host(&env).await;
        std::fs::remove_file(&f).unwrap();
        h.reload_all().await.unwrap();
        let cleaned: bool = eval(&h, "return mare._cleaned == true").await;
        h.shutdown().await;
        assert!(cleaned, "the reload returned before the plugin's cleanup finished");
    })
    .await
}

const ZERO_INTERVAL: &str = r#"return { name = "zero-every", apply = function(ctx)
  mare._ticks = 0
  ctx:every(0, function() mare._ticks = mare._ticks + 1 end)
end }"#;

/// A zero (or already elapsed) interval still yields between runs: the host stays responsive and
/// the callback runs a bounded number of times per turn. Fidelity review B1-4
/// (review/ck/fidelity-decisions.md).
#[tokio::test]
async fn a_zero_interval_yields_between_runs() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "zero-every", ZERO_INTERVAL);
        let h = host(&env).await;
        let ticks = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            exec(&h, "mare.task.sleep(20)").await;
            eval::<i64>(&h, "return mare._ticks").await
        })
        .await
        .expect("a zero interval starved the host");
        h.shutdown().await;
        assert!(ticks > 0, "the interval never ran");
        assert!(ticks < 100_000, "the interval ran without yielding: {ticks}");
    })
    .await
}

const SHARED_A: &str = r#"return { name = "shared-a", apply = function(ctx)
  mare._shared_runs = mare._shared_runs or 0
  mare._shared = mare._shared or function() mare._shared_runs = mare._shared_runs + 1 end
  ctx:on_dispose(mare._shared)
end }"#;
const SHARED_B: &str = r#"return { name = "shared-b", apply = function(ctx)
  mare._shared_runs = mare._shared_runs or 0
  mare._shared = mare._shared or function() mare._shared_runs = mare._shared_runs + 1 end
  ctx:on_dispose(mare._shared)
end }"#;

/// One cleanup function registered by two plugins is two registrations: disposing one runs it
/// once and leaves the other's. cordis-lua test/lib/capture_spec.lua:232 (b60 #4); fidelity
/// review "共享 disposer".
#[tokio::test]
async fn a_cleanup_shared_by_two_plugins_runs_once_per_registration() {
    local(async {
        let env = TestEnv::new().await;
        let a = write_plugin(&env, "shared-a", SHARED_A);
        let b = write_plugin(&env, "shared-b", SHARED_B);
        let h = host(&env).await;
        std::fs::remove_file(&a).unwrap();
        h.reload_all().await.unwrap();
        let after_a: i64 = eval(&h, "return mare._shared_runs").await;
        std::fs::remove_file(&b).unwrap();
        h.reload_all().await.unwrap();
        let after_b: i64 = eval(&h, "return mare._shared_runs").await;
        h.shutdown().await;
        // (today reload_all also restarts the unchanged plugin, so `after_a` counts its restart
        // too; what matters is that B's registration survives A's going and runs once more)
        assert!(after_a >= 1, "A's registration ran");
        assert_eq!(
            after_b - after_a,
            1,
            "B's registration of the shared cleanup was lost with A's: {after_a} -> {after_b}"
        );
    })
    .await
}

const HOST_PROBE: &str = r#"return { name = "host-probe", apply = function(ctx)
  local function leaks(x)
    if type(x) ~= "table" and type(x) ~= "userdata" then return nil end
    for _, k in ipairs({ "host", "_host", "root_spawn" }) do
      local ok, v = pcall(function() return x[k] end)
      if ok and v ~= nil then return k end
    end
    return nil
  end
  mare._apply_leak = leaks(ctx) or (pcall(function() return ctx.fiber end) and leaks(ctx.fiber)) or "none"
  ctx.tools:register("host_probe", { description = "probe", parameters = { type = "object" },
    execute = function(_, tctx)
      mare._tool_leak = leaks(ctx) or leaks(tctx) or "none"
      return "ok"
    end })
end }"#;

/// The host's root spawn is not reachable from plugin code — neither from a plugin's ctx nor
/// from inside a tool it registered (a restricted execution must not escape through it).
/// Fidelity review B2-1 (review/ck/fidelity-decisions.md: "root spawn 不可经 ctx.host /
/// Future._host 取得 … 补受限 peer、工具、host 三类端到端测试"); the restricted-peer case needs
/// an RPC peer and is left to CK-4's connection fibers.
#[tokio::test]
async fn the_hosts_root_spawn_is_not_reachable_from_plugin_or_tool_code() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "host-probe", HOST_PROBE);
        let h = host(&env).await;
        global(
            &h,
            "CALL",
            mare_shared::lua::json_to_lua(
                h.lua(),
                &serde_json::json!({ "id": "t1", "name": "host_probe", "arguments": {} }),
            )
            .unwrap(),
        );
        exec(&h, "T:execute(nil, CALL, {})").await;
        let (apply_leak, tool_leak): (String, String) =
            eval(&h, "return mare._apply_leak, tostring(mare._tool_leak)").await;
        let p = problems(&h);
        h.shutdown().await;
        assert_eq!(apply_leak, "none", "a plugin's ctx exposes the host: {p}");
        assert_eq!(tool_leak, "none", "a tool's context exposes the host: {p}");
    })
    .await
}

const BAIL_A: &str = r#"return { name = "bail-a", apply = function(ctx)
  ctx:on("probe/bail", function() mare._bail_calls = (mare._bail_calls or "") .. "a"; return nil end)
end }"#;
const BAIL_B: &str = r#"return { name = "bail-b", apply = function(ctx)
  ctx:on("probe/bail", function() mare._bail_calls = (mare._bail_calls or "") .. "b"; return "B" end)
end }"#;
const BAIL_C: &str = r#"return { name = "bail-c", apply = function(ctx)
  ctx:on("probe/bail", function() mare._bail_calls = (mare._bail_calls or "") .. "c"; return "C" end)
end }"#;

/// `bail` asks listeners in registration order and stops at the first non-nil answer, which it
/// returns. Cordis packages/core/tests/events.spec.ts (bail) via cordis-lua
/// test/core/events_spec.lua.
#[tokio::test]
async fn bail_returns_the_first_answer_in_registration_order_and_stops_there() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "bail-a", BAIL_A);
        write_plugin(&env, "bail-b", BAIL_B);
        write_plugin(&env, "bail-c", BAIL_C);
        let h = host(&env).await;
        let (answer, calls): (String, String) =
            eval(&h, r#"local r = C:bail("probe/bail") return tostring(r), mare._bail_calls"#).await;
        h.shutdown().await;
        assert_eq!((answer.as_str(), calls.as_str()), ("B", "ab"), "first non-nil answer, later listeners not asked");
    })
    .await
}
