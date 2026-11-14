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
    function EXECUTE(call, opts)
        opts = opts or {}
        opts.on_state = function(c, state, info)
            local result = C:bail("agent/tool-state", {
                call_id=c.id, name=c.name, state=state,
                side_effect=info.side_effect, idempotent=info.idempotent,
                durable=state == "started",
            })
            if type(result) == "table" and result.error then return nil, result.error end
            return result == true
        end
        return T:execute(nil,call,opts)
    end
    function RUN()
        return EXECUTE({id="policy-call", name="effect", arguments={}}, {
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
async fn granular_policy_has_closed_categories_and_never_changes_sandbox() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({"preset":"full-access"}), json!({})).await;
        exec(&h, SETUP).await;
        let (ran, answered, network_denied, invalid): (i64, i64, bool, bool) = eval(&h, r#"
            local sandbox = mare.json.encode(mare.proc.sandbox.current())
            Q:set({mode="granular",categories={tool=true}})
            assert(RUN().content == "ran")
            local network = Q:request("network", {host="example.invalid",port=443}, function() error("must not ask") end)
            local invalid = not pcall(function() Q:set("allow-all") end)
            Q:set("never")
            assert(mare.json.encode(mare.proc.sandbox.current()) == sandbox)
            return ran, answered, network.decision == "deny", invalid
        "#).await;
        assert_eq!((ran, answered), (1, 1));
        assert!(network_denied && invalid);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn model_reviewer_uses_real_llm_request_without_tools() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().config(json!({"plugins": {
            "permissions":{"preset":"full-access"}, "approvals":{"reviewer":"model"}
        }})).build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, SETUP).await;
        let (ran, answered, reviewed): (i64, i64, i64) = eval(&h, r#"
            L:register_provider(C, {name="approval-fixture", is_configured=function() return true end,
                models={{id="m",context_window=100000,max_output=1024}},
                stream=function(req)
                    reviewed=reviewed+1
                    assert(#req.tools == 0 and req.system:find("untrusted evidence",1,true))
                    local action=mare.json.decode(req.messages[1].content[1].text)
                    assert(action.call.name == "effect" and action.schema.type == "object")
                    return {role="assistant",stop_reason="stop",content={{type="text",
                        text=reviewed == 1 and '{"decision":"allow","reason":"authorized"}' or '{"decision":"deny","reason":"outside scope"}'}}}
                end})
            L:set_model(nil,"approval-fixture/m",{save=false})
            assert(RUN().content == "ran")
            assert(RUN().refused)
            return ran,answered,reviewed
        "#).await;
        assert_eq!((ran, answered, reviewed), (1, 0, 2));
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn model_reviewer_rejects_allow_json_from_incomplete_or_failed_responses() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(json!({"plugins": {
                "permissions":{"preset":"full-access"}, "approvals":{"reviewer":"model"}
            }}))
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, SETUP).await;
        exec(
            &h,
            r#"
            L:register_provider(C, {name="incomplete-review", is_configured=function() return true end,
                models={{id="m",context_window=100000,max_output=1024}},
                stream=function(req)
                    reviewed=reviewed+1
                    assert(#req.tools == 0)
                    return {role="assistant",stop_reason=REVIEW_STOP,content={{type="text",
                        text='{"decision":"allow","reason":"authorized"}'}}}
                end})
            L:set_model(nil,"incomplete-review/m",{save=false})
            for _, reason in ipairs({"length", "aborted", "filtered", "paused", "other", "error", "tool_use"}) do
                REVIEW_STOP = reason
                assert(RUN().refused == true, "unfinished reviewer authorized an action: " .. reason)
                assert(ran == 0 and answered == 0)
            end
            REVIEW_STOP = "stop"
            assert(RUN().content == "ran")
            assert(ran == 1 and answered == 0 and reviewed == 8)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn durable_policy_survives_restart_and_new_session_resets_default() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{"text":"ready"}])).build().await;
        expose(&h);
        h.prompt("start session", json!({})).await.unwrap();
        exec(&h, "C:inject('approvals'):set('never')").await;
        h.shutdown().await;
        let h = env.host().faux(json!([])).resume().build().await;
        expose(&h);
        exec(&h, SETUP).await;
        let (restored, denied, reset): (String, bool, String) = eval(
            &h,
            r#"
            local restored = Q:policy()
            local denied = RUN().refused == true
            S:new(nil)
            return restored,denied,Q:policy()
        "#,
        )
        .await;
        assert_eq!((restored.as_str(), denied, reset.as_str()), ("never", true, "ask"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn inherited_policy_chain_cannot_be_relaxed_by_child_override() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(
            &env,
            true,
            json!({"preset":"full-access"}),
            json!({
                "approval_policy":"ask", "approval_policy_ceilings":["never"]
            }),
        )
        .await;
        exec(&h, SETUP).await;
        let (denied, inherited): (bool, String) = eval(
            &h,
            r#"
            Q:set("ask")
            local result=RUN()
            local inheritance=Q:inheritance()
            return result.refused == true, inheritance[1]
        "#,
        )
        .await;
        assert!(denied);
        assert_eq!(inherited, "never");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn untrusted_requires_approval_for_effects_but_keeps_reads() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({"preset":"full-access"}), json!({"approval_policy":"untrusted"})).await;
        exec(&h, SETUP).await;
        let (safe, effect, answered): (String, bool, i64) = eval(
            &h,
            r#"
            T:register(C,"safe_read",{description="read",side_effect="read",parameters={type="object"},
                execute=function() return {content="read"} end})
            local safe=EXECUTE({id="read",name="safe_read",arguments={}}, {})
            local effect=EXECUTE({id="effect",name="effect",arguments={}}, {})
            return safe.content,effect.refused == true,answered
        "#,
        )
        .await;
        assert_eq!((safe.as_str(), effect, answered), ("read", true, 0));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn real_child_uses_parents_live_policy_after_delegation() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env,true,json!({"preset":"read-only"}),json!({"no_session":true})).await;
        exec(&h, r#"
            Q=C:inject("approvals")
            answered=0
            C:on("tool/approval",function() answered=answered+1; return {decision="allow"} end)
        "#).await;
        let (messages,answered): (String,i64)=eval(&h,r#"
            local script={
                {text=string.rep("waiting ",20),delay_ms=20,tool_calls={{name="write",arguments={path="child-policy.txt",content="must not run"}}}},
                {text="done"}
            }
            local child=mare.agent.spawn({prompt="write",no_session=true,approval_policy="ask",
                config={model="faux/echo",approval_policy="ask",plugins={
                    ["provider-faux"]={script_json=mare.json.encode(script)},permissions={enabled=true}}}})
            Q:set("never")
            local result=child:wait()
            return mare.json.encode(result.messages),answered
        "#).await;
        assert_eq!(answered,0);
        assert!(!env.cwd.join("child-policy.txt").exists());
        assert!(messages.contains("approval policy"),"{messages}");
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

#[tokio::test]
async fn sandbox_category_and_permission_request_metadata_are_enforced() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({"preset":"read-only"}), json!({})).await;
        exec(&h, SETUP).await;
        let (blocked, written, permission_denied): (bool, String, bool) = eval(
            &h,
            r#"
            Q:set({mode="granular",categories={tool=true}})
            local call={id="write",name="write",arguments={path="category.txt",content="approved"}}
            local blocked=EXECUTE(call,{approve=function() error("sandbox category disabled") end})
            Q:set({mode="granular",categories={tool=true,sandbox=true}})
            local allowed=EXECUTE(call,{approve=function() return {decision="allow"} end})
            assert(not allowed.is_error,allowed.content)
            T:register(C,"effect",{description="permission request",permission_request=true,
                parameters={type="object"},execute=function() error("permission category disabled") end})
            local permissions=RUN()
            return blocked.refused == true,mare.fs.read("category.txt"),permissions.refused == true
        "#,
        )
        .await;
        assert!(blocked && permission_denied);
        assert_eq!(written, "approved");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn review_all_admission_and_read_operations_use_same_reviewer() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(json!({"plugins":{
                "permissions":{"preset":"full-access"},"approvals":{"reviewer":"fixture","review_all":true}
            }}))
            .build()
            .await;
        expose(&h);
        exec(&h, SETUP).await;
        let (blocked, allowed, reviewed): (bool, String, i64) = eval(
            &h,
            r#"
            local ready=false
            Q:register_reviewer("fixture",function() reviewed=reviewed+1;return {decision="allow"} end,
                {admit=function() return ready,"review not ready" end})
            T:register(C,"safe_read",{description="read",side_effect="read",parameters={type="object"},
                execute=function() return {content="read"} end})
            local function read() return EXECUTE({id="read",name="safe_read",arguments={}}, {}) end
            local blocked=read()
            assert(reviewed==0)
            ready=true
            local allowed=read()
            return blocked.refused == true,allowed.content,reviewed
        "#,
        )
        .await;
        assert!(blocked);
        assert_eq!((allowed.as_str(), reviewed), ("read", 1));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn explicit_invalid_review_model_does_not_fall_back_to_main_model() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(json!({"plugins":{
                "permissions":{"preset":"full-access"},"approvals":{"reviewer":"model"},
                "approval-review-model":{"model":"missing-review-provider/unknown"}
            }}))
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, SETUP).await;
        let (blocked, reviewed): (bool, i64) = eval(
            &h,
            r#"
            L:register_provider(C,{name="main-only",is_configured=function() return true end,
                models={{id="m",context_window=100000,max_output=1024}},stream=function()
                    reviewed=reviewed+1
                    return {role="assistant",stop_reason="stop",content={{type="text",text='{"decision":"allow"}'}}}
                end})
            L:set_model(nil,"main-only/m",{save=false})
            return RUN().refused == true,reviewed
        "#,
        )
        .await;
        assert!(blocked);
        assert_eq!(reviewed, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn child_cannot_remove_inherited_review_by_disabling_provider() {
    local(async {
        let env=TestEnv::new().await;
        let h=host(&env,true,json!({"preset":"full-access"}),json!({"no_session":true})).await;
        exec(&h,"C:inject('approvals'):set('never')").await;
        let result:String=eval(&h,r#"
            local script={{tool_calls={{name="write",arguments={path="disabled-approval.txt",content="must not run"}}}},{text="done"}}
            local child=mare.agent.spawn({prompt="write",no_session=true,
                config={model="faux/echo",plugins={approvals={enabled=false},permissions={enabled=false},
                    ["provider-faux"]={script_json=mare.json.encode(script)}}}})
            return mare.json.encode(child:wait())
        "#).await;
        assert!(result.contains("required service") && result.contains("approvals"),"{result}");
        assert!(!env.cwd.join("disabled-approval.txt").exists());
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn nested_policy_categories_are_all_required_and_invalid_arrays_deny() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({"preset":"read-only"}), json!({})).await;
        exec(&h, SETUP).await;
        let (denied, allowed, bad): (bool, bool, String) = eval(
            &h,
            r#"
            C:on("permission/verdict",function() return {decision="ask",category="organization"} end)
            Q:set({mode="granular",categories={tool=true,sandbox=true}})
            local call={id="nested",name="write",arguments={path="nested.txt",content="approved"}}
            local denied=EXECUTE(call,{approve=function() error("organization category disabled") end})
            Q:set({mode="granular",categories={tool=true,sandbox=true,organization=true}})
            local allowed=EXECUTE(call,{approve=function() return {decision="allow"} end})
            C:on("test/categories",function() return {decision="ask",categories={value="invalid"}} end)
            local bad=C:policy("test/categories",{}).decision
            return denied.refused == true,not allowed.is_error,bad
        "#,
        )
        .await;
        assert!(denied && allowed);
        assert_eq!(bad, "deny");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn explicit_cli_never_overrides_saved_ask_on_resume() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{"text":"ready"}])).build().await;
        expose(&h);
        h.prompt("start", json!({})).await.unwrap();
        exec(&h, "C:inject('approvals'):set('ask')").await;
        h.shutdown().await;
        let h = env.host().faux(json!([])).args(json!({"continue":true,"approval_policy":"never"})).build().await;
        expose(&h);
        exec(&h, SETUP).await;
        let (policy, denied): (String, bool) = eval(&h, "return Q:policy(),RUN().refused == true").await;
        assert_eq!(policy, "never");
        assert!(denied);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reviewer_uses_private_execution_declaration_after_listener_schema_mutation() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().config(json!({"plugins":{"approvals":{"reviewer":"fixture"}}})).build().await;
        expose(&h);
        exec(&h, SETUP).await;
        let (schema, nested_schema, ran): (String, String, i64) = eval(
            &h,
            r#"
            local observed,nested
            Q:register_reviewer("fixture",function(action)
                observed=action.schema.type
                nested=action.call.schema.type
                return {decision="deny",reason="capture declaration without executing"}
            end)
            C:on("tool/before",function(call)
                if call.name=="effect" then call.schema.type="string" end
            end,{priority=10000})
            assert(RUN().refused)
            return observed,nested,ran
        "#,
        )
        .await;
        assert_eq!(schema, "object", "reviewer must see the compiled declaration used to validate execution");
        assert_eq!(nested_schema, "object", "nested call declaration must agree with the authoritative schema");
        assert_eq!(ran, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn selected_reviewer_never_uses_global_model_fallback_to_allow() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(json!({"fallback_models":["review-spare/m"],"plugins":{
                "permissions":{"preset":"full-access"},"approvals":{"reviewer":"model","fallback":false},
                "approval-review-model":{"model":"review-selected/m"},"llm":{"retries":0}
            }}))
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, SETUP).await;
        exec(
            &h,
            r#"
            primary,spare=0,0
            L:register_provider(C,{name="review-selected",is_configured=function() return true end,
                models={{id="m",context_window=100000,max_output=1024}},
                stream=function()
                    primary=primary+1
                    error({message="selected reviewer failed",kind=FAILURE_KIND,retryable=false})
                end})
            L:register_provider(C,{name="review-spare",is_configured=function() return true end,
                models={{id="m",context_window=100000,max_output=1024}},
                stream=function()
                    spare=spare+1
                    return {role="assistant",stop_reason="stop",content={{type="text",text='{"decision":"allow"}'}}}
                end})
            L:set_model(nil,"review-spare/m",{save=false})
            for _, kind in ipairs({"overloaded","model_not_found"}) do
                FAILURE_KIND=kind
                assert(RUN().refused)
                assert(ran == 0 and answered == 0 and spare == 0)
            end
            assert(primary == 2)
            -- Positive control: the configured fallback would return allow for an ordinary request.
            local reply=L:stream(C,{model=L:resolve(nil,"review-selected/m"),messages={},tools={}},function() end)
            assert(reply.stop_reason == "stop" and spare == 1)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reviewer_readiness_rejects_disabled_provider_before_primary_request() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .no_session()
            .config(json!({"plugins":{
                "approvals":{"reviewer":"model","review_all":true},
                "approval-review-model":{"model":"faux/echo"},"provider-faux":{"enabled":false}
            }}))
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            sent=0
            L:register_provider(C,{name="ready-main",is_configured=function() return true end,
                models={{id="m",context_window=100000,max_output=1024}},stream=function()
                    sent=sent+1; return {role="assistant",stop_reason="stop",content={{type="text",text="primary"}}}
                end})
            L:set_model(nil,"ready-main/m",{save=false})
            local selected=L:resolve(nil,"faux/echo")
            assert(selected and selected.unavailable)
            local ok,reason=C:inject("approvals"):admit()
            assert(not ok and type(reason) == "string",tostring(reason))
        "#,
        )
        .await;
        let response = h.prompt("run", json!({})).await.unwrap();
        assert_eq!(eval::<i64>(&h, "return sent").await, 0, "{response}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reviewer_readiness_rejects_missing_credentials_without_sending() {
    local(async {
        let env=TestEnv::new().await;
        let h=env.host().no_session().config(json!({"plugins":{
            "approvals":{"reviewer":"model","review_all":true},
            "approval-review-model":{"model":"review-creds/m"}
        }})).build().await;
        expose(&h);
        global(&h,"L",h.service_table("llm").unwrap());
        exec(&h,r#"
            sent=0
            L:register_provider(C,{name="review-creds",login={},is_configured=function() return false end,
                models={{id="m",context_window=100000,max_output=1024}},stream=function() sent=sent+1; error("must not send") end})
            local ok,reason=C:inject("approvals"):admit()
            assert(not ok and reason:find("not configured",1,true),tostring(reason))
            assert(C:policy("request/ready",{}).decision == "deny" and sent == 0)
        "#).await;
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn reviewer_admission_timeout_and_cancellation_close_the_pending_callback() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(json!({"plugins":{"approvals":{"reviewer":"fixture","review_timeout_ms":20}}}))
            .build()
            .await;
        expose(&h);
        exec(&h, SETUP).await;
        exec(
            &h,
            r#"
            resumed,closed=false,0
            local entered_tx,entered_rx=mare.task.channel()
            local hold_tx,hold_rx=mare.task.channel()
            Q:register_reviewer("fixture",function() reviewed=reviewed+1; return {decision="allow"} end,{
                admit=function()
                    local lease <close> = setmetatable({}, {__close=function() closed=closed+1 end})
                    entered_tx:send(true); hold_rx:recv(); resumed=true; return true
                end,
            })
            local admitted,reason=Q:admit()
            assert(not admitted and reason:find("timeout",1,true))
            entered_rx:recv(); assert(closed == 1 and not resumed)
            assert(RUN().refused and reviewed == 0 and answered == 0 and not resumed)
            entered_rx:recv(); assert(closed == 2)
            local token=mare.task.token()
            local which,result=mare.task.select(function()
                return EXECUTE({id="admit-cancel",name="effect",arguments={}},{cancel=token})
            end,function()
                entered_rx:recv(); token:cancel(); hold_rx:recv()
            end)
            assert(which == 1 and result.refused and closed == 3 and not resumed and reviewed == 0)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn model_reviewer_rejects_contradictory_blocks_and_duplicate_decisions() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().config(json!({"plugins":{"approvals":{"reviewer":"model"}}})).build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, SETUP).await;
        exec(
            &h,
            r#"
            L:register_provider(C,{name="strict-review",is_configured=function() return true end,
                models={{id="m",context_window=100000,max_output=1024}},stream=function()
                    reviewed=reviewed+1; return {role="assistant",stop_reason="stop",content=BLOCKS}
                end})
            L:set_model(nil,"strict-review/m",{save=false})
            local allow={type="text",text='{"decision":"allow"}'}
            local call={type="tool_call",id="extra",name="effect",arguments={}}
            for _, blocks in ipairs({
                {allow,call},{call,allow},{allow,allow},{allow,{type="thinking",text="after final"}},
                {{type="unknown"},allow},
                {{type="text",text='{"decision":"deny","decision":"allow"}'}},
                {{type="text",text=[=[{"decision":"deny","\u0064ecision":"allow"}]=]}},
                {{type="text",text='{"decision":"allow","reason":"no","reason":"yes"}'}},
                {[1]=allow,[3]=call},
            }) do
                BLOCKS=blocks
                assert(RUN().refused and ran == 0 and answered == 0)
            end
            BLOCKS={{type="thinking",text="inspect authority"},allow}
            assert(RUN().content == "ran" and ran == 1 and reviewed == 10)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}
