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
