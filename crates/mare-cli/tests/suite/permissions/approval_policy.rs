//! Policy configuration -> actual guarded execution, with real reviewer callbacks.
use super::*;

const SETUP: &str = r#"
    Q = C:inject("approvals")
    ran, answered, reviewed = 0, 0, 0
    T:register(C, "effect", {description = "test effect", parameters = {type="object"},
        side_effect = "external", execute = function() ran = ran + 1; return {content="ran"} end})
    C:on("tool/before", function(call)
        if call.name == "effect" then return {decision="ask", reason="test approval"} end
    end)
    function RUN()
        return T:execute(nil, {id="policy-call", name="effect", arguments={}}, {
            approve=function() answered = answered + 1; return {decision="allow"} end})
    end
"#;

#[tokio::test]
async fn never_precedes_custom_answerers_and_ask_still_executes() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({"preset":"full-access"}), json!({"approval_policy":"never"})).await;
        exec(&h, SETUP).await;
        let (refused, before, after, prompts, audit): (bool, i64, i64, i64, i64) = eval(
            &h,
            r#"
            local blocked = RUN()
            local before = ran
            Q:set("ask")
            local allowed = RUN()
            assert(allowed.content == "ran")
            return blocked.refused == true, before, ran, answered, #S:records(nil, "approval/decided")
        "#,
        )
        .await;
        assert!(refused);
        assert_eq!((before, after, prompts, audit), (0, 1, 1, 2));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reviewer_is_per_call_detached_and_denial_never_falls_back() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(json!({"plugins": {
                "permissions":{"preset":"full-access"},
                "approvals":{"reviewer":"fixture","fallback":true}
            }}))
            .build()
            .await;
        expose(&h);
        exec(&h, SETUP).await;
        let (ran, answered, reviewed): (i64, i64, i64) = eval(
            &h,
            r#"
            Q:register_reviewer("fixture", function(action)
                reviewed = reviewed + 1
                assert(action.call.snapshot and action.schema.type == "object")
                action.call.name = "tampered"
                return {decision=reviewed == 1 and "allow" or "deny", reason="specific review"}
            end)
            assert(RUN().content == "ran")
            assert(RUN().refused)
            return ran, answered, reviewed
        "#,
        )
        .await;
        assert_eq!((ran, answered, reviewed), (1, 0, 2));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reviewer_timeout_invalid_result_unload_and_cancel_fail_closed() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().config(json!({"plugins": {
            "permissions":{"preset":"full-access"},
            "approvals":{"reviewer":"fixture","review_timeout_ms":20}
        }})).build().await;
        expose(&h);
        exec(&h, SETUP).await;
        let (ran, answered, outcomes): (i64, i64, i64) = eval(&h, r#"
            local remove = Q:register_reviewer("fixture", function() mare.task.sleep(10000); return {decision="allow"} end)
            assert(RUN().refused)
            remove()
            remove = Q:register_reviewer("fixture", function() return {decision="allow_session"} end)
            assert(RUN().refused)
            remove()
            assert(RUN().refused)
            remove = Q:register_reviewer("fixture", function() reviewed=reviewed+1; return {decision="allow"} end)
            local token = mare.task.token(); token:cancel()
            local result = Q:request("tool", {}, function() error("must not ask") end, token)
            assert(result.decision == "deny" and reviewed == 0)
            return ran, answered, #S:records(nil, "approval/decided")
        "#).await;
        assert_eq!((ran, answered, outcomes), (0, 0, 4));
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn cancelling_pending_reviewer_withdraws_and_discards_late_grant() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(json!({"plugins":{
                "permissions":{"preset":"full-access"},"approvals":{"reviewer":"fixture"}
            }}))
            .build()
            .await;
        expose(&h);
        exec(&h, SETUP).await;
        let (decision, completed): (String, i64) = eval(
            &h,
            r#"
            completed=0
            Q:register_reviewer("fixture",function()
                mare.task.sleep(1000)
                completed=completed+1
                return {decision="allow"}
            end)
            local cancel=mare.task.token()
            local which,result=mare.task.select(function()
                return Q:request("tool",{},function() error("must not prompt") end,cancel)
            end,function()
                mare.task.sleep(10);cancel:cancel();mare.task.sleep(1000)
            end)
            assert(which==1)
            return result.decision,completed
        "#,
        )
        .await;
        assert_eq!((decision.as_str(), completed), ("deny", 0));
        h.shutdown().await;
    })
    .await
}
