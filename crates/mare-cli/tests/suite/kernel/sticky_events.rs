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
    if !mare_kernel::Kernel::cordis_tree() {
        return; // the old path has no sticky events
    }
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

const STUCK: &str = r#"return { name = "stuck", apply = function(ctx)
  ctx:on_dispose(function() mare.task.sleep(1500) end)
end }"#;
const QUICK: &str = r#"return { name = "quick", apply = function(ctx)
  ctx:on_dispose(function() end)
end }"#;

/// Bounded shutdown, boot side (R7): `booted.close()` returns the tree's close Future and
/// `booted.unsettled()` names what has not finished unloading, so the kernel can stop waiting at
/// its deadline and report the rest as unconfirmed.
#[tokio::test]
async fn close_lists_the_plugins_whose_cleanup_has_not_finished() {
    if !mare_kernel::Kernel::cordis_tree() {
        return;
    }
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
               mare.task.sleep(100)
               return before, booted.unsettled(), rawequal(f, booted.close())"#,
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
