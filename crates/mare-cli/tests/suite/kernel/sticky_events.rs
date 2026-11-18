//! Sticky one-shot lifecycle events on the cordis tree (CK-2 §13, dsh appReady): until the deferred
//! rows have started, a listener registered after `app/ready` / `ui/ready` fired runs once at once
//! with the same arguments; after that (a plugin a /reload restarts or adds) nothing is replayed,
//! as on the old path (Fable batch 11).

use crate::common::*;

const LATE: &str = r#"return { name = "late", apply = function(ctx)
  mare._late = {}
  ctx:on("app/ready", function(ev) table.insert(mare._late, "app/ready:" .. tostring(ev and ev.marker)) end)
  ctx:on("ui/ready", function() table.insert(mare._late, "ui/ready") end)
  ctx:on("probe/plain", function() table.insert(mare._late, "probe/plain") end)
end }"#;

/// The deferred start gets the replay: a deferred plugin's late listener runs once with the
/// arguments app/ready had. After the deferred rows started, the replay is over: a plugin added
/// later and started by a reload gets nothing (as on the old path; Fable batch 11).
#[tokio::test]
async fn the_deferred_start_gets_the_replay_and_a_later_plugin_does_not() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("deferred.lua"),
            r#"return { name = "deferred", startup = "deferred", apply = function(ctx)
  mare._deferred = {}
  ctx:on("app/ready", function() table.insert(mare._deferred, "app/ready") end)
end }"#,
        )
        .unwrap();
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        let deferred: Vec<String> = eval(&h, "return mare._deferred").await;
        assert_eq!(deferred, ["app/ready"], "the deferred plugin got app/ready once");
        std::fs::write(dir.join("late.lua"), LATE).unwrap();
        h.reload_all().await.unwrap();
        let seen: Vec<String> = eval(&h, "return mare._late").await;
        h.shutdown().await;
        assert!(seen.is_empty(), "no replay after the deferred start: {seen:?}");
    })
    .await
}

const STUCK: &str = r#"return { name = "stuck", cordis = true, apply = function(ctx)
  ctx:effect(function() return function() mare.task.sleep(1500) end end)
end }"#;
const QUICK: &str = r#"return { name = "quick", cordis = true, apply = function(ctx)
  ctx:effect(function() return function() end end)
end }"#;

/// Bounded shutdown, boot side (R7): `booted.close()` returns the tree's close Future and
/// `booted.unsettled()` names what has not finished unloading, so the kernel can stop waiting at
/// its deadline and report the rest as unconfirmed.
#[tokio::test]
async fn close_lists_the_plugins_whose_cleanup_has_not_finished() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stuck.lua"), STUCK).unwrap();
        std::fs::write(dir.join("quick.lua"), QUICK).unwrap();
        let b = env.host().user_plugins().no_session();
        let h = mare_host::Host::new(b.opts).await.unwrap();
        h.kernel.expose_test_boot();
        let (before, during, same): (Vec<String>, Vec<String>, bool) = eval(
            &h,
            r#"local booted = require("mare_kernel.test").boot()
               local before = booted.unsettled()
               local f = booted.close()
               -- the quick cleanup finishes within a second even under load; the stuck one sleeps 1.5 s
               local function has(list, name) for _, n in ipairs(list) do if n == name then return true end end end
               local now = booted.unsettled()
               for _ = 1, 100 do
                 if not has(now, "quick") then break end
                 mare.task.sleep(10)
                 now = booted.unsettled()
               end
               return before, now, rawequal(f, booted.close())"#,
        )
        .await;
        assert!(before.contains(&"stuck".to_string()) && before.contains(&"quick".to_string()), "{before:?}");
        assert!(same, "close() returns the same Future when called again");
        assert!(during.contains(&"stuck".to_string()), "a cleanup still running is unsettled: {during:?}");
        assert!(!during.contains(&"quick".to_string()), "a finished one is not: {during:?}");
        h.shutdown().await;
    })
    .await
}

/// A plugin whose unload began before the close (a reload, a plugin turned off) has left its
/// runtime's list; the close report still names it while it unloads (audit B2 ⑤).
#[tokio::test]
async fn an_unload_begun_before_the_close_still_counts_as_unsettled() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stuck.lua"), STUCK).unwrap();
        let b = env.host().user_plugins().no_session();
        let h = mare_host::Host::new(b.opts).await.unwrap();
        h.kernel.expose_test_boot();
        let unsettled: Vec<String> = eval(
            &h,
            r#"local booted = require("mare_kernel.test").boot()
               local root = booted.test_ctx().cordis
               for _, rt in root.registry._internal:pairs() do
                 if rt.name == "stuck" then
                   for _, fiber in ipairs(rt.fibers:values()) do fiber:dispose() end
                 end
               end
               booted.close()
               -- the others' cleanups finish at once; the stuck one sleeps 1.5 s
               mare.task.sleep(300)
               return booted.unsettled()"#,
        )
        .await;
        h.shutdown().await;
        assert!(unsettled.contains(&"stuck".to_string()), "the unload in flight is not named: {unsettled:?}");
    })
    .await
}

const NEVER: &str = r#"return { name = "never", cordis = true, apply = function(ctx)
  ctx:effect(function() return function() local _, rx = mare.task.channel() rx:recv() end end)
end }"#;
const DONE: &str = r#"return { name = "done", cordis = true, apply = function(ctx)
  ctx:effect(function() return function() mare._done_cleanup = true end end)
end }"#;

/// Bounded shutdown, kernel side (R7): `shutdown_until` closes the tree, stops waiting at its
/// deadline although one plugin's cleanup never returns, and reports that plugin (and only it)
/// as unconfirmed; the others have unloaded.
#[tokio::test]
async fn shutdown_until_stops_at_the_deadline_and_names_the_cleanup_that_never_returns() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("never.lua"), NEVER).unwrap();
        std::fs::write(dir.join("done.lua"), DONE).unwrap();
        let b = env.host().user_plugins().no_session();
        let h = mare_host::Host::new(b.opts).await.unwrap();
        let started = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        let unconfirmed = h.kernel.shutdown_until(deadline).await;
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "returned at the deadline, not after: {took:?}");
        assert!(unconfirmed.contains(&"never".to_string()), "{unconfirmed:?}");
        assert!(!unconfirmed.contains(&"done".to_string()), "{unconfirmed:?}");
        let done: bool = eval(&h, "return mare._done_cleanup == true").await;
        assert!(done, "the other plugins unloaded");
    })
    .await
}

const LOGS: &str = r#"return { name = "logs", apply = function(ctx)
  ctx.logger("logs"):warn("through the cordis logger")
  mare._logged = true
end }"#;

/// A cordis built-in service read through the transition layer (here the logger) is not bound to
/// the caller: `ctx.logger(name)` (the callable LoggerService) works as in cordis (render::theme_auto broke on it).
#[tokio::test]
async fn a_legacy_plugin_calls_cordis_built_in_services_without_a_caller() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("logs.lua"), LOGS).unwrap();
        let b = env.host().user_plugins().no_session();
        let h = mare_host::Host::new(b.opts).await.unwrap();
        let logged: bool = eval(&h, "return mare._logged == true").await;
        let problems = h.kernel.problems().join("\n");
        h.shutdown().await;
        assert!(logged, "the plugin's apply went through: {problems}");
    })
    .await
}

/// The `-r <id>` session, then a new one, then a full reload: what the reload does to the session
/// plugin's startup (Fable batch 11).
async fn resume_new_then_reload() -> (String, String, i64) {
    let env = TestEnv::new().await;
    let script = serde_json::json!([{ "text": "one" }, { "text": "two" }, { "text": "three" }]);
    let first = env.host().faux(script.clone()).build().await;
    expose(&first);
    first.prompt("first", serde_json::json!({})).await.unwrap();
    let resumed_id: String = eval(&first, "return C.session:info().id").await;
    first.shutdown().await;

    let h = env.host().faux(script).args(serde_json::json!({ "resume": resumed_id })).build().await;
    expose(&h);
    assert_eq!(eval::<String>(&h, "return C.session:info().id").await, resumed_id, "-r opened the session");
    exec(&h, "C.session:new()").await;
    h.prompt("second", serde_json::json!({})).await.unwrap();
    let new_id: String = eval(&h, "return C.session:info().id").await;
    assert_ne!(new_id, resumed_id);
    exec(&h, r#"mare._starts = 0 C:on("session/start", function() mare._starts = mare._starts + 1 end)"#).await;
    h.reload_all().await.unwrap();
    let (after, starts): (String, i64) = eval(&h, "return C.session:info().id, mare._starts").await;
    h.shutdown().await;
    (new_id, after, starts)
}

/// Fable batch 11: the sticky replay of app/ready serves the deferred start only. A full
/// `/reload` restarts every plugin; replayed to them, the session plugin would run its startup
/// again and fire `session/start`.
#[tokio::test]
async fn a_full_reload_does_not_replay_startup_to_the_restarted_plugins() {
    local(async {
        let (_, _, starts) = resume_new_then_reload().await;
        assert_eq!(starts, 0, "the reload fired session/start again");
    })
    .await
}

/// After `-r <id>` and a new session, a full reload must keep the new session.
#[tokio::test]
#[ignore = "BUG: a full /reload switches the conversation back to the -r session (also on main 2dcf6049, old path, so not the sticky replay; Fable batch 11) — session domain"]
async fn a_full_reload_keeps_the_session_the_user_moved_to() {
    local(async {
        let (new_id, after, _) = resume_new_then_reload().await;
        assert_eq!(after, new_id, "the reload switched the conversation back to the -r session");
    })
    .await
}
