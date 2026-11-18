//! The `policy` host plugin (batch-10 §2.4.3; SPEC 3.2 security decisions): voters register with
//! the service as effects of their plugin's fiber, the owning service decides, and Rust folds the
//! votes fail-closed.

use super::{host, write_plugin};
use crate::common::*;

const VOTERS: &str = r#"return { name = "voters", inject = { "policy" }, apply = function(ctx)
  local policy = ctx.policy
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
  local policy = ctx.policy
  mare._decide = function(point, call) return policy:decide(point, { call }) end
  mare._rewrite = function(call) return policy:rewrite("tool/rewrite", call) end
end }"#;

#[tokio::test]
async fn eval_approver_votes_on_escalation_requests() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(
            &env,
            "eval-approver",
            include_str!(
                "../../../../../evals/tasks/dev-sandbox-escalation/environment/plugins/eval-approver/init.lua"
            ),
        );
        write_plugin(&env, "decider", DECIDER);
        let h = host(&env).await;
        let (allow, deny, reason): (String, String, String) = eval(
            &h,
            r#"local yes = mare._decide("tool/approval", { arguments = {
                   sandbox_permissions = "require_escalated", justification = "write report" } })
               local no = mare._decide("tool/approval", { arguments = { sandbox_permissions = "require_escalated" } })
               return yes.decision, no.decision, tostring(no.reason)"#,
        )
        .await;
        assert_eq!(allow, "allow", "a complete escalation request must be approved");
        assert_eq!(deny, "deny", "an incomplete escalation request must be refused: {reason}");
        assert!(reason.contains("not approved"), "unexpected refusal: {reason}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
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
/// when a policy service voter or rewriter comes or goes. An ordinary listener leaves an approval
/// valid (flip F2: the first tool call of `-p` was refused with "approval changed before execution").
#[tokio::test]
async fn only_policy_relevant_registrations_move_the_policy_epoch() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let epoch = || h.kernel.policy_epoch();
        let e0 = epoch();
        exec(&h, "local d = C.cordis:on('custom/ordinary', function() end) d()").await;
        assert_eq!(epoch(), e0, "an ordinary listener came and went");

        exec(&h, "mare._d = C.cordis:get('policy'):voter('tool/before', function() end)").await;
        let e1 = epoch();
        assert!(e1 > e0, "a listener on a policy point");
        exec(&h, "mare._d()").await;
        assert!(epoch() > e1, "its removal");

        let e2 = epoch();
        exec(&h, "mare._v = C.cordis:get('policy'):voter('tool/approval', function() end)").await;
        let e3 = epoch();
        assert!(e3 > e2, "a policy service voter");
        exec(&h, "mare._v()").await;
        assert!(epoch() > e3, "its disposal");

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn ordinary_listener_on_unlisted_point_does_not_vote() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let point = "custom/unlisted-policy";
        exec(&h, "C.cordis:on('custom/unlisted-policy', function() return { decision = 'deny' } end)").await;

        let decision = h.kernel.policy(point, mlua::MultiValue::new()).await.unwrap();
        assert_eq!(decision.get::<String>("decision").unwrap(), "allow", "an ordinary listener must not vote");
        assert_eq!(h.kernel.voter_count(point), 0);
        assert_eq!(h.kernel.listener_count(point), 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn ordinary_listener_on_listed_point_does_not_move_policy_epoch() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let before = h.kernel.policy_epoch();
        exec(&h, "mare._listener = C.cordis:on('tool/before', function() end)").await;
        let added = h.kernel.policy_epoch();
        exec(&h, "mare._listener()").await;
        let removed = h.kernel.policy_epoch();
        assert_eq!((added, removed), (before, before), "ordinary listener registration and removal");
        h.shutdown().await;
    })
    .await
}

/// `ctx.policy:epoch()` reads the policy epoch; `ctx.policy:has_voters(point)` whether a point has
/// voters now (ck2-interface §14.12 ④: what ctx:policy_epoch / ctx:has_listeners were for).
#[tokio::test]
async fn the_policy_service_reads_the_epoch_and_whether_a_point_has_voters() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(
            &env,
            "nat",
            r#"return { name = "nat", inject = { "policy" }, apply = function(ctx)
  mare._epoch = function() return ctx.policy:epoch() end
  mare._has = function(point) return ctx.policy:has_voters(point) end
  mare._vote = function(point) return ctx.policy:voter(point, function() end) end
end }"#,
        );
        let h = host(&env).await;
        let epoch: i64 = eval(&h, "return mare._epoch()").await;
        assert_eq!(epoch as u64, h.kernel.policy_epoch());
        let before: bool = eval(&h, "return mare._has('session/before-fork')").await;
        assert!(!before);
        exec(&h, "mare._dispose = mare._vote('session/before-fork')").await;
        let (has, moved): (bool, bool) =
            eval(&h, &format!("return mare._has('session/before-fork'), mare._epoch() > {epoch}")).await;
        assert!(has && moved, "has {has}, epoch moved {moved}");
        exec(&h, "mare._dispose()").await;
        assert!(!eval::<bool>(&h, "return mare._has('session/before-fork')").await);
        h.shutdown().await;
    })
    .await
}

/// `policy:decide(point, args, { require_explicit_approval = true })`: the producer-declared option
/// reaches the fold through the Lua service (types/mare/services/ctx.lua `policy_with`; the Rust
/// producers pass it as PolicyOptions, approvals/net.rs, approvals/child.rs). With it, a point
/// nobody votes on, or where every voter abstains, is an `unavailable` deny; without it, allow.
#[tokio::test]
async fn decide_with_require_explicit_approval_denies_when_nobody_answers() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(
            &env,
            "explicit",
            r#"return { name = "explicit", inject = { "policy" }, apply = function(ctx)
  local policy = ctx.policy
  mare._has = function(point) return policy:has_voters(point) end
  mare._vote = function(point, vote) return policy:voter(point, function() return vote end) end
  mare._decide = function(point, opts)
    local d = policy:decide(point, { { name = "probe", arguments = {} } }, opts)
    return d.decision .. "|" .. tostring(d.unavailable == true)
  end
end }"#,
        );
        let h = host(&env).await;
        assert!(!eval::<bool>(&h, "return mare._has('session/before-fork')").await, "the point has no voters here");
        let decide = |opts: &'static str| {
            let h = h.clone();
            async move { eval::<String>(&h, &format!("return mare._decide('session/before-fork', {opts})")).await }
        };
        let explicit = "{ require_explicit_approval = true }";
        assert_eq!(decide("nil").await, "allow|false", "nobody votes, no option: allow");
        assert_eq!(decide(explicit).await, "deny|true", "nobody votes, explicit approval required: unavailable deny");
        exec(&h, "mare._abstain = mare._vote('session/before-fork', nil)").await;
        assert_eq!(decide("nil").await, "allow|false", "an abstaining voter, no option: allow");
        assert_eq!(decide(explicit).await, "deny|true", "only abstaining voters, explicit approval required: deny");
        exec(&h, "mare._abstain() mare._allow = mare._vote('session/before-fork', 'allow')").await;
        assert_eq!(decide(explicit).await, "allow|false", "an explicit allow satisfies the option");
        h.shutdown().await;
    })
    .await
}
