//! init.lua's `mare.on` / `mare.policy.voter` (CK-3): native registrations on the host's fiber. A
//! waterfall listener takes the around form and passes on with `next`; a decision point is voted on
//! with `mare.policy.voter`; `mare.on` on a decision point is a listener, not a voter.

use super::*;

#[tokio::test]
async fn init_lua_listeners_are_native_and_vote_only_through_policy_voter() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.on("probe/wf", function(v, next) return next(v .. "+init") end)
            mare.policy.voter("tool/before", function(call)
              if call.name == "blocked" then return { decision = "deny", reason = "init.lua says no" } end
            end)
            -- a listener on a decision point does not take part in the decision
            mare.on("tool/before", function() mare._init_saw_tool_before = true return { decision = "deny" } end)
            "#,
        )
        .unwrap();
        let h = env.host().user_config(true).no_session().build().await;
        expose(&h);
        let (wf, blocked, other): (String, String, String) = eval(
            &h,
            r#"local bus = C.cordis.bus
            return bus:waterfall("probe/wf", "s"),
              C:policy("tool/before", { name = "blocked" }).decision,
              C:policy("tool/before", { name = "other" }).decision"#,
        )
        .await;
        let owners = h.kernel.listener_owners("tool/before");
        h.shutdown().await;
        assert_eq!(wf, "s+init", "the waterfall listener passed on with next ({blocked}, {other}, {owners:?})");
        assert_eq!(blocked, "deny", "mare.policy.voter voted");
        assert_eq!(other, "allow", "mare.on on a decision point is not a voter");
        assert!(owners.iter().any(|o| o == "<root>"), "the voter is the host fiber's: {owners:?}");
    })
    .await
}
