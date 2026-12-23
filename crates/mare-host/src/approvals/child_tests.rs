//! Unit tests for `approvals/child.rs`.

use super::*;

#[tokio::test]
async fn parent_child_approval_and_shared_rule_preserve_json_null_fields() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = std::env::temp_dir().join(format!("mare-child-null-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let host = Host::new(crate::HostOptions {
                cwd: dir.clone(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({"model":"faux/echo","plugins":{"permissions":{"enabled":false}}}),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({"no_session":true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let source = mare_kernel::PluginSource {
                name_hint: "child-null-permissions".into(),
                origin: mare_kernel::Origin::Builtin,
                path: None,
                code: Some(
                    br#"
                    return { name = "child-null-permissions", provide = { "permissions" },
                        apply = function(ctx)
                            local Permissions = require("cordis").class("ChildNullPermissions", mare.Service)
                            function Permissions:constructor(c)
                                Permissions.super.constructor(self, c, "permissions")
                            end
                            function Permissions:preset() return "ask" end
                            function Permissions:get() return {} end
                            function Permissions:list() return { data = {} } end
                            function Permissions:presets() return {} end
                            function Permissions:set() end
                            function Permissions:rules() return {} end
                            function Permissions:check() return {} end
                            function Permissions:describe() return {} end
                            function Permissions:add_rules() end
                            function Permissions:request() return {} end
                            function Permissions:grants() return {} end
                            function Permissions:describe_request() return {} end
                            function Permissions:resolve_request() return {} end
                            function Permissions:commit_request() end
                            function Permissions:policy_revision() return 0 end
                            function Permissions:is_partial() return false end
                            function Permissions:sensitive_suppression() return { suppressed = false, forward = false } end
                            function Permissions:rule_verdict(call)
                                if call and call.arguments and call.arguments.mode == mare.json.null then
                                    return { decision = "allow" }
                                end
                                return { decision = "deny", reason = "mode=null was dropped in rule_verdict" }
                            end
                            ctx:plugin(Permissions)
                        end }
                    "#,
                ),
            };
            let def = host.kernel.load_def(&source).unwrap();
            let (replaced, refused) = host.kernel.merge_defs(vec![def]);
            assert!(replaced.is_empty() && refused.is_empty());
            host.kernel.start().await.unwrap();
            assert!(host.service_table("permissions").is_some());
            let lua = host.lua();
            let ctx = host.kernel.host_ctx().unwrap();
            lua.globals().set("child_null_ctx", ctx).unwrap();
            lua.load(
                r#"
                    child_null_ctx:get("policy"):voter("tool/approval", function(call)
                        if call and call.arguments and call.arguments.mode == mare.json.null then
                            return { decision = "allow" }
                        end
                        return { decision = "deny", reason = "mode=null was dropped in tool/approval" }
                    end)
                    child_null_ctx:get("policy"):voter("tool/approval-host", function(call)
                        if call and call.arguments and call.arguments.mode == mare.json.null then
                            return { decision = "allow" }
                        end
                        return { decision = "deny", reason = "mode=null was dropped in tool/approval-host" }
                    end)
                    "#,
            )
            .exec()
            .unwrap();

            let call = serde_json::json!({"id":"c1","name":"bash","arguments":{"mode":null},
                "snapshot":"snapshot", "approval_key":"key", "access":{"state":"unknown"}});
            let info = serde_json::json!({"access_state":"unknown", "access_version":1, "tool_version":1});
            let verdict = serde_json::json!({"decision":"ask"});

            let policy_vote =
                host.child_policy_vote("tool/approval", &call, &info, &verdict).await.unwrap().unwrap();
            assert_eq!(policy_vote["decision"], "allow", "child_policy_vote dropped null: {policy_vote}");

            let (vote, _) = host.decide_child_approval(&call, &info, &verdict, None, false, true).await.unwrap();
            assert_eq!(vote["decision"], "allow", "decide_child_approval dropped null: {vote}");

            let rule = shared_rule::evaluate(&host, &call, &info).await.unwrap().unwrap();
            assert_eq!(rule["decision"], "allow", "shared_rule::evaluate dropped null: {rule}");

            host.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}

#[tokio::test]
async fn review_child_approval_handles_history_exceeding_10k_nodes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = std::env::temp_dir().join(format!("mare-child-history-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let host = Host::new(crate::HostOptions {
                cwd: dir.clone(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "enabled": false },
                        "approvals": { "reviewer": "fixture" }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({"no_session":true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua();
            let ctx = host.kernel.host_ctx().unwrap();
            lua.globals().set("child_hist_ctx", ctx).unwrap();
            lua.load(
                r#"
                    -- > 10,000 JSON nodes (2,500 messages * ~7 nodes = ~17,500 nodes)
                    local msgs = {}
                    for i = 1, 2500 do
                        msgs[i] = { role = "user", content = { { type = "text", text = "msg " .. i } } }
                    end
                    local agent = assert(child_hist_ctx:get("agent"))
                    agent:set_messages(msgs, { notify = false })
                    local approvals = assert(child_hist_ctx:get("approvals"))
                    approvals:register_reviewer("fixture", function(action)
                        assert(#action.history == 2500, "expected 2500 history entries, got " .. tostring(#action.history))
                        return { decision = "allow" }
                    end)
                    "#,
            )
            .exec()
            .unwrap();

            let call = serde_json::json!({"id":"c1","name":"bash","arguments":{"command":"echo hi"}});
            let info = serde_json::json!({});
            let verdict = serde_json::json!({"decision":"ask"});

            let (vote, source, _) =
                host.review_child_approval(false, false, false, &call, &info, &verdict, None).await.unwrap();
            assert_eq!(vote["decision"], "allow", "unexpected vote: {vote}");
            assert_eq!(source, "reviewer");

            host.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}

/// History beyond the lossless node budget, or carrying a non-JSON field, fails the review
/// (the caller turns it into a deny) before the reviewer sees a partial or lossy copy.
#[tokio::test]
async fn review_child_approval_rejects_over_budget_or_non_json_history() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = std::env::temp_dir().join(format!("mare-child-history-budget-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let host = Host::new(crate::HostOptions {
                cwd: dir.clone(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "enabled": false },
                        "approvals": { "reviewer": "fixture" }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({"no_session":true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua();
            let ctx = host.kernel.host_ctx().unwrap();
            lua.globals().set("child_budget_ctx", ctx).unwrap();
            lua.globals().set("MAX_NODES", mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES).unwrap();
            lua.load(
                r#"
                    REVIEWED = 0
                    local approvals = assert(child_budget_ctx:get("approvals"))
                    approvals:register_reviewer("fixture", function()
                        REVIEWED = REVIEWED + 1
                        return { decision = "allow" }
                    end)
                    function SET_HISTORY(kind)
                        local agent = assert(child_budget_ctx:get("agent"))
                        if kind == "big" then
                            -- each text part is 3 nodes: just over the budget in one message
                            local parts = {}
                            for i = 1, MAX_NODES // 3 + 1 do
                                parts[i] = { type = "text", text = "x" }
                            end
                            agent:set_messages({ { role = "user", content = parts } }, { notify = false })
                        else
                            agent:set_messages({ { role = "user", content = { { type = "text", text = "hi" } },
                                extra = function() end } }, { notify = false })
                        end
                    end
                    "#,
            )
            .exec()
            .unwrap();

            let call = serde_json::json!({"id":"c1","name":"bash","arguments":{"command":"echo hi"}});
            let info = serde_json::json!({});
            let verdict = serde_json::json!({"decision":"ask"});
            for kind in ["big", "function"] {
                lua.load(format!("SET_HISTORY('{kind}')")).exec_async().await.unwrap();
                let error = host
                    .review_child_approval(false, false, false, &call, &info, &verdict, None)
                    .await
                    .unwrap_err()
                    .to_string();
                let expected = if kind == "big" { "exceeds resource limit" } else { "unsupported JSON value" };
                assert!(error.contains(expected), "{kind}: {error}");
            }
            assert_eq!(lua.load("return REVIEWED").eval::<i64>().unwrap(), 0);

            host.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}

/// Lossless numeric round-trip on the child-approval path: integers and decimals in the projected history and in the
/// child's call reach the reviewer exactly; a call number Lua cannot hold fails the review
/// (deny) instead of being rounded or exposed as serde_json's private number map.
#[tokio::test]
async fn review_child_approval_numbers_are_exact_or_refused() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = std::env::temp_dir().join(format!("mare-child-numbers-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let host = Host::new(crate::HostOptions {
                cwd: dir.clone(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "enabled": false },
                        "approvals": { "reviewer": "fixture" }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({"no_session":true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua();
            lua.globals().set("child_num_ctx", host.kernel.host_ctx().unwrap()).unwrap();
            lua.load(
                r#"
                    REVIEWED = 0
                    local function show(n)
                        if type(n) ~= "number" then return type(n) end
                        return math.type(n) .. ":" .. (math.type(n) == "integer" and tostring(n) or ("%.17g"):format(n))
                    end
                    local approvals = assert(child_num_ctx:get("approvals"))
                    approvals:register_reviewer("fixture", function(action)
                        REVIEWED = REVIEWED + 1
                        local meta = action.history[1].meta
                        SEEN = {
                            hist_int = show(meta.i), hist_neg = show(meta.neg), hist_dec = show(meta.f),
                            call = show(action.call.arguments.n),
                        }
                        return { decision = "allow" }
                    end)
                    local agent = assert(child_num_ctx:get("agent"))
                    agent:set_messages({ { role = "user", content = { { type = "text", text = "hi" } },
                        meta = { i = 9007199254740993, neg = -42, f = 0.1 } } }, { notify = false })
                    "#,
            )
            .exec_async()
            .await
            .unwrap();

            let info = serde_json::json!({});
            let verdict = serde_json::json!({"decision":"ask"});
            let call_with = |raw: &str| -> serde_json::Value {
                let n: serde_json::Value = serde_json::from_str(raw).unwrap();
                assert_eq!(n.to_string(), raw, "the call must carry the exact number text");
                serde_json::json!({"id":"c1","name":"bash","arguments":{"command":"echo hi","n":n}})
            };

            for (raw, want) in [("9007199254740993", "integer:9007199254740993"), ("0.1", "float:0.1")] {
                let (vote, _, _) = host
                    .review_child_approval(false, false, false, &call_with(raw), &info, &verdict, None)
                    .await
                    .unwrap();
                assert_eq!(vote["decision"], "allow", "{raw}: {vote}");
                let seen: std::collections::HashMap<String, String> = lua.load("return SEEN").eval().unwrap();
                assert_eq!(seen["hist_int"], "integer:9007199254740993", "{seen:?}");
                assert_eq!(seen["hist_neg"], "integer:-42", "{seen:?}");
                let float = |s: &str| s.strip_prefix("float:").map(|v| v.parse::<f64>().unwrap());
                assert_eq!(float(&seen["hist_dec"]), Some(0.1), "{seen:?}");
                match float(want) {
                    Some(f) => assert_eq!(float(&seen["call"]), Some(f), "{raw}: {seen:?}"),
                    None => assert_eq!(seen["call"], want, "{raw}: {seen:?}"),
                }
            }
            let reviewed_ok = lua.load("return REVIEWED").eval::<i64>().unwrap();
            assert_eq!(reviewed_ok, 2);

            for raw in ["1.00000000000000001", "18446744073709551616"] {
                let error = host
                    .review_child_approval(false, false, false, &call_with(raw), &info, &verdict, None)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("cannot be represented losslessly"), "{raw}: {error}");
                assert!(!error.contains("$serde_json"), "{raw}: private number map leaked: {error}");
            }
            assert_eq!(
                lua.load("return REVIEWED").eval::<i64>().unwrap(),
                reviewed_ok,
                "refused calls reach no reviewer"
            );

            host.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}

#[test]
fn approval_source_roundtrips_cancelled_variant() {
    for (wire, expected) in [
        (Some("rule"), ApprovalSource::Rule),
        (Some("user"), ApprovalSource::User),
        (Some("policy"), ApprovalSource::Policy),
        (Some("none"), ApprovalSource::None),
        (Some("error"), ApprovalSource::Error),
        (Some("reviewer"), ApprovalSource::Reviewer),
        (Some("cancelled"), ApprovalSource::Cancelled),
        (Some("other"), ApprovalSource::ApprovalPolicy),
        (None, ApprovalSource::ApprovalPolicy),
    ] {
        let parsed = ApprovalSource::from_wire(wire);
        assert_eq!(parsed, expected);
        assert!(!parsed.as_str().is_empty());
    }
    let unavail = child_unavailable("parent ended");
    assert_eq!(unavail["decision"], "deny");
    assert_eq!(unavail["unavailable"], true);
}
