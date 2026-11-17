//! Sticky one-shot lifecycle events on the cordis tree (CK-2 §13, dsh appReady): a listener
//! registered after `app/ready` / `ui/ready` fired runs once at once with the same arguments; an
//! event that has not fired, or any other event, is not replayed.

use crate::common::*;

const LATE: &str = r#"return { name = "late", apply = function(ctx)
  mare._late = {}
  ctx:on("app/ready", function(ev) table.insert(mare._late, "app/ready:" .. tostring(ev and ev.marker)) end)
  ctx:on("ui/ready", function() table.insert(mare._late, "ui/ready") end)
  ctx:on("probe/plain", function() table.insert(mare._late, "probe/plain") end)
end }"#;

#[tokio::test]
async fn a_listener_added_after_app_ready_runs_once_with_its_arguments() {
    local(async {
        let env = TestEnv::new().await;
        let b = env.host().user_plugins().no_session();
        let h = mare_host::Host::new(b.opts).await.unwrap();
        h.emit_json("app/ready", serde_json::json!({ "marker": 7 })).await;
        h.emit_json("probe/plain", serde_json::json!({})).await;
        let dir = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("late.lua"), LATE).unwrap();
        h.reload_all().await.unwrap();
        let seen: Vec<String> = eval(&h, "return mare._late").await;
        h.shutdown().await;
        assert_eq!(seen, ["app/ready:7"], "only the fired sticky event is replayed, once");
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
