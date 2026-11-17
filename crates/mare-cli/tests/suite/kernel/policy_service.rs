//! The `policy` host plugin (batch-10 §2.4.3; SPEC 3.2 security decisions): voters register with
//! the service as effects of their plugin's fiber, the owning service decides, and Rust folds the
//! votes fail-closed. Runs on the cordis tree (MARE_CORDIS_TREE=1) until it is the default.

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
    let h = mare_host::Host::new(env.host().user_plugins().no_session().opts).await.unwrap();
    expose(&h);
    h
}

const VOTERS: &str = r#"return { name = "voters", inject = { "policy" }, apply = function(ctx)
  -- the legacy ctx keeps its old `policy` dispatch method: reach the service by name
  local policy = ctx:inject("policy")
  mare._log = {}
  -- allow unless the call is "bad"; then deny (the first deny stops the rest)
  policy:voter("tool/before", function(call)
    table.insert(mare._log, "plain")
    if call.name == "bad" then return { decision = "deny", reason = "bad call" } end
  end)
  -- prepend: runs first
  policy:voter("tool/before", function(call)
    table.insert(mare._log, "first")
  end, { prepend = true })
  -- one decision slot: only the earliest registered of a slot runs
  policy:voter("tool/before", function() table.insert(mare._log, "slot-a") end, { slot = "obs" })
  policy:voter("tool/before", function() table.insert(mare._log, "slot-b") end, { slot = "obs" })
  -- a voter that fails or exceeds its timeout is a deny
  policy:voter("tool/approval", function(call)
    if call.name == "boom" then error("voter crashed") end
    if call.name == "slow" then mare.task.sleep(200) end
  end, { timeout_ms = 50 })
  policy:rewriter("tool/rewrite", function(call)
    return { path = "/rewritten/" .. call.arguments.path }
  end)
end }"#;

const DECIDER: &str = r#"return { name = "decider", inject = { "policy" }, apply = function(ctx)
  local policy = ctx:inject("policy")
  mare._decide = function(point, call) return policy:decide(point, { call }) end
  mare._rewrite = function(call) return policy:rewrite("tool/rewrite", call) end
end }"#;

#[tokio::test]
#[ignore = "CK-E: runs on the cordis tree (MARE_CORDIS_TREE=1) until it is the default; passes there"]
async fn voters_are_registrations_and_the_fold_is_fail_closed() {
    local(async {
        let env = TestEnv::new().await;
        let voters = write_plugin(&env, "voters", VOTERS);
        write_plugin(&env, "decider", DECIDER);
        let h = host(&env).await;
        let decide = |point: &'static str, name: &'static str| {
            let h = h.clone();
            async move {
                eval::<String>(
                    &h,
                    &format!(
                        "mare._log = {{}} local d = mare._decide('{point}', {{ name = '{name}', arguments = {{}} }}) \
                         return d.decision .. '|' .. table.concat(mare._log, ',') .. '|' .. tostring(d.reason)"
                    ),
                )
                .await
            }
        };
        let allowed = decide("tool/before", "ok").await;
        // prepend first, then registration order; only the earliest voter of the "obs" slot runs
        assert!(allowed.starts_with("allow|first,plain,slot-a|"), "{allowed}; {}", h.kernel.problems().join("\n"));
        let denied = decide("tool/before", "bad").await;
        assert!(denied.starts_with("deny|first,plain|"), "the first deny stops the rest: {denied}");
        assert!(decide("tool/approval", "boom").await.starts_with("deny|"), "a crashing voter is a deny");
        assert!(decide("tool/approval", "slow").await.starts_with("deny|"), "a timed out voter is a deny");
        let rewritten: String = eval(
            &h,
            "local r = mare._rewrite({ name = 'read', arguments = { path = 'x' } }) return tostring(r.ok) .. ' ' .. r.arguments.path",
        )
        .await;
        assert_eq!(rewritten, "true /rewritten/x");
        // the voters go with their plugin
        std::fs::remove_file(&voters).unwrap();
        h.reload_all().await.unwrap();
        let after = decide("tool/before", "bad").await;
        assert!(!after.starts_with("deny|"), "a removed plugin's voter still voted: {after}");
        h.shutdown().await;
    })
    .await
}

/// The policy epoch (an approval's fingerprint, rechecked before an approved call runs) moves only
/// when what a decision would answer may change: a voter or rewriter of the policy service, or a
/// listener on a policy point or on an event dispatched as policy. An ordinary listener — a deferred
/// plugin starting in the background, a reload — leaves an approval valid (flip F2: the first tool
/// call of `-p` was refused with "approval changed before execution").
#[tokio::test]
async fn only_policy_relevant_registrations_move_the_policy_epoch() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let epoch = || h.kernel.policy_epoch();
        let e0 = epoch();
        exec(&h, "local d = C:on('custom/ordinary', function() end) d()").await;
        assert_eq!(epoch(), e0, "an ordinary listener came and went");

        exec(&h, "mare._d = C:on('tool/before', function() end)").await;
        let e1 = epoch();
        assert!(e1 > e0, "a listener on a policy point");
        exec(&h, "mare._d()").await;
        assert!(epoch() > e1, "its removal");

        let e2 = epoch();
        exec(&h, "mare._v = C:inject('policy'):voter('tool/approval', function() end)").await;
        let e3 = epoch();
        assert!(e3 > e2, "a policy service voter");
        exec(&h, "mare._v()").await;
        assert!(epoch() > e3, "its disposal");

        // an event becomes policy-relevant once it is dispatched as policy
        let e4 = epoch();
        exec(&h, "local d = C:on('custom/gate', function() end) d()").await;
        assert_eq!(epoch(), e4, "not dispatched as policy yet");
        exec(&h, "C:policy('custom/gate', {})").await;
        exec(&h, "C:on('custom/gate', function() end)").await;
        assert!(epoch() > e4, "a listener on an event dispatched as policy");
        h.shutdown().await;
    })
    .await
}
