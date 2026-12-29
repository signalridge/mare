//! `/permission rules`: listing the rules in effect and revoking a remembered one.

use super::*;
use std::path::PathBuf;

/// `RULES(needle, answer, before)` opens `/permission rules`, asks to revoke the row whose label
/// has `needle` (none: just closes the list) and answers the question with `answer`; `before`
/// runs while that question is open. Returns the labels first listed. `NOTES` holds the notices.
const RULES: &str = r#"
    NOTES = {}
    mare.ui.connected = function() return true end
    mare.ui.notify = function(text, level) NOTES[#NOTES + 1] = { text = text, level = level } end
    function RULES(needle, answer, before)
        local labels, opened, asked = {}, false, 0
        mare.ui.select = function(opts)
            if opened then return nil, "cancelled" end
            opened = true
            local hit
            for i, item in ipairs(opts.items) do
                labels[i] = item.label
                if needle and not item.header and not item.disabled and item.label:find(needle, 1, true) then hit = i end
            end
            assert(hit or not needle, "not listed: " .. tostring(needle))
            if not hit then return nil, "cancelled" end
            return hit, 1, "ctrl+d", ""
        end
        mare.ui.confirm = function()
            asked = asked + 1
            if before then before() end
            return answer
        end
        NOTES = {}
        C.cordis:get("commands"):run("/permission rules")
        assert(asked == (needle and 1 or 0), "asked " .. asked .. " times")
        return labels
    end
    function PUSH() return VOTE(BASH("git push origin x", "all", "x")).decision end
"#;

fn rules_path(env: &TestEnv) -> PathBuf {
    env.home.path().join("state/permissions.json")
}

fn write_rules(env: &TestEnv, rules: Value) -> String {
    let file = rules_path(env);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let text = json!({ "version": 1, "rules": rules }).to_string();
    std::fs::write(&file, &text).unwrap();
    text
}

fn read_rules(env: &TestEnv) -> String {
    std::fs::read_to_string(rules_path(env)).unwrap()
}

async fn rules_host(env: &TestEnv, args: Value) -> std::sync::Arc<mare_host::Host> {
    let h = host(env, true, json!({ "accept_partial": ["fs_protect"] }), args).await;
    exec(&h, VOTE).await;
    exec(&h, RULES).await;
    h
}

fn git_push() -> Value {
    json!({ "argv": ["git", "push"], "decision": "allow", "scope": "all" })
}

fn make_lint() -> Value {
    json!({ "argv": ["make", "lint"], "decision": "allow" })
}

/// A rule saved by "Allow and remember" stops allowing once revoked, is recorded in the session,
/// and leaves everything else in the file as it was, unknown fields included.
#[tokio::test]
async fn revoking_a_remembered_rule_asks_again_and_keeps_the_rest_of_the_file() {
    local(async {
        let env = TestEnv::new().await;
        let before = json!({
            "version": 1,
            "note": { "by": "a newer mare", "list": [], "none": null },
            "rules": [make_lint(), { "tool": "x", "decision": "allow", "future_field": [1, { "a": 2 }] }],
        });
        std::fs::create_dir_all(rules_path(&env).parent().unwrap()).unwrap();
        std::fs::write(rules_path(&env), before.to_string()).unwrap();
        let h = rules_host(&env, json!({ "no_session": true })).await;
        exec(
            &h,
            r#"local c = BASH("git push origin main", "all", "publish")
               local v = VOTE(c)
               C.cordis:get("bus"):emit("pipeline/approval-decided", { call = c, decision = "allow_amend", amendment = v.amendment })"#,
        )
        .await;
        h.shutdown().await;

        let h = rules_host(&env, json!({})).await;
        let (saved, revoked, level, recorded): (String, String, String, Option<String>) = eval(
            &h,
            r#"local saved = PUSH()
               RULES("git push", true)
               local record = S:list_records("permission/revoke").data[1]
               return saved, PUSH(), NOTES[1].level, record and table.concat(record.rule.argv, " ")"#,
        )
        .await;
        h.shutdown().await;
        assert_eq!((saved.as_str(), revoked.as_str()), ("allow", "ask"));
        assert_eq!((level.as_str(), recorded.as_deref()), ("success", Some("git push")));
        assert_eq!(serde_json::from_str::<Value>(&read_rules(&env)).unwrap(), before);
    })
    .await
}

/// Another live session stops using a revoked rule at its next call, without a restart.
#[tokio::test]
async fn a_revoke_reaches_another_live_session() {
    local(async {
        let env = TestEnv::new().await;
        write_rules(&env, json!([git_push()]));
        let a = rules_host(&env, json!({ "no_session": true })).await;
        let b = rules_host(&env, json!({ "no_session": true })).await;
        assert_eq!(eval::<String>(&a, "return PUSH()").await, "allow");
        assert_eq!(eval::<String>(&b, "return PUSH()").await, "allow");
        exec(&a, r#"RULES("git push", true)"#).await;
        assert_eq!(eval::<String>(&b, "return PUSH()").await, "ask");
        a.shutdown().await;
        b.shutdown().await;
    })
    .await
}

/// The file another writer changed while the question was open is what the revoke works on. An
/// entry that is already gone changes nothing, and a rule added meanwhile is kept. Ports dim
/// crates/dimcode/tests/cli_flow/permission.rs:1638
/// (permissions_remove_refuses_a_rule_that_is_no_longer_listed) and :1668
/// (permissions_remove_keeps_a_rule_another_client_added).
#[tokio::test]
async fn a_revoke_works_on_the_file_as_other_writers_left_it() {
    local(async {
        let env = TestEnv::new().await;
        write_rules(&env, json!([git_push(), make_lint()]));
        let h = rules_host(&env, json!({ "no_session": true })).await;
        global(&h, "FILE", rules_path(&env).to_str().unwrap());

        let added = json!({ "argv": ["cargo", "test"], "decision": "allow" });
        let outside = json!({ "version": 1, "rules": [make_lint(), added] }).to_string();
        global(&h, "OUTSIDE", outside.as_str());
        let level: String = eval(
            &h,
            r#"RULES("git push", true, function() assert(mare.fs.write(FILE, OUTSIDE)) end)
               return NOTES[1].level"#,
        )
        .await;
        assert_eq!(level, "warning", "a stale entry is not reported as revoked");
        assert_eq!(read_rules(&env), outside, "a stale entry writes nothing");

        let outside = json!({ "version": 1, "rules": [git_push(), make_lint(), added] }).to_string();
        global(&h, "OUTSIDE", outside.as_str());
        let level: String = eval(
            &h,
            r#"RULES("make lint", true, function() assert(mare.fs.write(FILE, OUTSIDE)) end)
               return NOTES[1].level"#,
        )
        .await;
        h.shutdown().await;
        assert_eq!(level, "success");
        let left: Value = serde_json::from_str(&read_rules(&env)).unwrap();
        assert_eq!(left["rules"], json!([git_push(), added]), "the outside additions survive the revoke");
    })
    .await
}

/// A corrupt or unsupported file is shown as unreadable and never written, whether it was broken
/// before the list opened or while the question was open (same contract as
/// `unsupported_version_permissions_file_is_refused_and_not_overwritten`).
#[tokio::test]
async fn a_revoke_never_overwrites_an_unreadable_file() {
    local(async {
        let env = TestEnv::new().await;
        let unsupported = json!({ "version": 99, "rules": [git_push(), make_lint()] }).to_string();
        for (broken, reason) in [("{ not json", "corrupt"), (unsupported.as_str(), "unsupported version")] {
            write_rules(&env, json!([git_push(), make_lint()]));
            let h = rules_host(&env, json!({ "no_session": true })).await;
            global(&h, "FILE", rules_path(&env).to_str().unwrap());
            global(&h, "BROKEN", broken);
            let (level, listed): (String, Vec<String>) = eval(
                &h,
                r#"RULES("git push", true, function() assert(mare.fs.write(FILE, BROKEN)) end)
                   local level = NOTES[1].level
                   return level, RULES()"#,
            )
            .await;
            h.shutdown().await;
            assert_eq!(level, "error", "{reason}");
            assert_eq!(read_rules(&env), broken, "{reason}");
            assert!(listed.iter().any(|label| label.contains(reason)), "{reason}: {listed:?}");
            assert!(!listed.iter().any(|label| label.contains("git push")), "{reason}: {listed:?}");
        }
    })
    .await
}

/// Answering No, or closing the question, revokes nothing.
#[tokio::test]
async fn declining_the_question_revokes_nothing() {
    local(async {
        let env = TestEnv::new().await;
        let saved = write_rules(&env, json!([git_push()]));
        let h = rules_host(&env, json!({ "no_session": true })).await;
        for answer in ["false", "nil"] {
            let (decision, notes): (String, usize) =
                eval(&h, &format!(r#"RULES("git push", {answer}); return PUSH(), #NOTES"#)).await;
            assert_eq!((decision.as_str(), notes), ("allow", 0), "{answer}");
            assert_eq!(read_rules(&env), saved, "{answer}");
        }
        h.shutdown().await;
    })
    .await
}

/// Where nobody can answer a picker (no UI at all, or a client without a responder) the command
/// prints every rule in effect, with the plugin that added one.
#[tokio::test]
async fn without_a_responder_the_rules_are_printed() {
    local(async {
        let env = TestEnv::new().await;
        write_rules(&env, json!([git_push()]));
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(
            env.config_dir().join("plugins/rule_source.lua"),
            r#"return {
                name = "rule-source",
                inject = { "permissions" },
                apply = function(ctx)
                    ctx.permissions:add_rules({ { argv = { "terraform" }, decision = "forbidden" } })
                end,
            }"#,
        )
        .unwrap();
        let h = env
            .host()
            .user_plugins()
            .config(json!({ "plugins": { "permissions": {
                "enabled": true,
                "accept_partial": ["fs_protect"],
                "rules": [{ "tool": "webfetch", "decision": "prompt" }],
            } } }))
            .no_session()
            .project_trusted(true)
            .build_exposed()
            .await;
        let printed: Vec<String> = eval(
            &h,
            r#"local printed = {}
               mare.ui.notify = function(text) printed[#printed + 1] = text end
               mare.ui.connected = function() return false end
               mare.ui.select = function() error("nobody can answer a picker") end
               C.cordis:get("commands"):run("/permission rules")
               mare.ui.connected = function() return true end
               mare.ui.select = function() return nil, "unavailable" end
               C.cordis:get("commands"):run("/permission rules")
               return printed"#,
        )
        .await;
        h.shutdown().await;
        assert_eq!(printed.len(), 2, "{printed:?}");
        for text in &printed {
            for part in ["git push", "webfetch", "terraform", "rule-source"] {
                assert!(text.contains(part), "missing {part}: {text}");
            }
        }
    })
    .await
}

/// a `rules_host` where writes and network access ask
async fn read_only_host(env: &TestEnv) -> std::sync::Arc<mare_host::Host> {
    let h = host(
        env,
        true,
        json!({ "preset": "read-only", "accept_partial": ["fs_protect"] }),
        json!({ "no_session": true }),
    )
    .await;
    exec(&h, VOTE).await;
    exec(&h, RULES).await;
    exec(&h, ANSWER).await;
    h
}

/// Answers a vote as the user would: "allow for this session", or "allow and remember".
const ANSWER: &str = r#"
    function ANSWER(call, decision, info)
        local v = VOTE(call, info)
        assert(v.decision == "ask", "expected a question: " .. v.decision)
        C.cordis:get("bus"):emit("pipeline/approval-decided", { call = call, decision = decision, amendment = v.amendment })
    end
"#;

/// An "allow for this session" approval of a command and a session-only tool rule can each be
/// revoked: the call asks again, and what was not revoked keeps allowing.
#[tokio::test]
async fn revoking_a_session_approval_asks_again() {
    local(async {
        let env = TestEnv::new().await;
        let h = read_only_host(&env).await;
        exec(
            &h,
            r#"
            WRITES = { side_effect = "write" }
            function SAVE(path) return { id = "s" .. math.random(1e9), name = "save", arguments = { path = path } } end
            function DECIDE()
                return table.concat({
                    VOTE(BASH("git push origin x", "all", "x")).decision,
                    VOTE(BASH("make lint", "all", "x")).decision,
                    VOTE(SAVE("a.txt"), WRITES).decision,
                    VOTE(SAVE("b.txt"), WRITES).decision,
                }, " ")
            end
            ANSWER(BASH("git push origin x", "all", "x"), "allow_session")
            ANSWER(BASH("make lint", "all", "x"), "allow_session")
            ANSWER(SAVE("a.txt"), "allow_amend", WRITES)"#,
        )
        .await;
        assert_eq!(eval::<String>(&h, "return DECIDE()").await, "allow allow allow allow");

        exec(&h, r#"RULES("git push", true)"#).await;
        assert_eq!(eval::<String>(&h, "return DECIDE()").await, "ask allow allow allow");
        // the tool rule covered every call; the one answered keeps its own approval
        exec(&h, r#"RULES("allow tool `save`", true)"#).await;
        assert_eq!(eval::<String>(&h, "return DECIDE()").await, "ask allow allow ask");
        exec(&h, r#"RULES("`save` ", true)"#).await;
        assert_eq!(eval::<String>(&h, "return DECIDE()").await, "ask allow ask ask");
        h.shutdown().await;
    })
    .await
}

/// Revoking one granted write directory keeps the other, and the model is told so at its next
/// step. Ports dim crates/dim-app-server/tests/transport_flow/session_grants.rs:5
/// (a_session_grant_admits_the_next_write_until_it_is_removed).
#[tokio::test]
async fn revoking_a_grant_takes_back_only_that_right() {
    local(async {
        let env = TestEnv::new().await;
        let dirs = ["grant-a", "grant-b"].map(|name| {
            let dir = env.cwd.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dunce::canonicalize(dir).unwrap().to_string_lossy().into_owned()
        });
        let h = read_only_host(&env).await;
        global(&h, "A", dirs[0].as_str());
        global(&h, "B", dirs[1].as_str());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            STEPS, LAST = 0, nil
            C.cordis:get("policy"):voter("tool/approval", function() return { decision = "allow", scope = "session" } end)
            L:register_provider({
                provider = "cap",
                is_configured = function() return true end,
                models = { { model_id = "m", context_window = 100000, max_output = 1024 } },
                stream = function(req)
                    STEPS, LAST = STEPS + 1, mare.json.encode(req.messages)
                    if STEPS == 1 then
                        return { role = "assistant", stop_reason = "tool_use", content = { {
                            type = "tool_call", id = "grant", name = "request_permissions",
                            arguments = { additional_permissions = { write = { A, B } },
                                justification = "write both", scope = "session" },
                        } } }
                    end
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
                end,
            })
            L:set_model("cap/m", { save = false })"#,
        )
        .await;
        // the latest announcement of the grants in what the model was sent
        const ANNOUNCED: &str = r#"
            local at, from = nil, 1
            while true do
                local i = LAST:find("Active transient permission grants", from, true)
                if not i then break end
                at, from = i, i + 1
            end
            return at and LAST:sub(at, LAST:find("</system-reminder>", at, true)) or """#;
        h.prompt("grant", json!({})).await.unwrap();
        let before: String = eval(&h, ANNOUNCED).await;
        assert!(before.contains("grant-a") && before.contains("grant-b"), "{before}");

        let left: Vec<String> = eval(&h, r#"RULES("grant-a", true) return P:grants().write"#).await;
        assert_eq!(left, [dirs[1].clone()]);
        h.prompt("again", json!({})).await.unwrap();
        let after: String = eval(&h, ANNOUNCED).await;
        assert!(!after.contains("grant-a") && after.contains("grant-b"), "{after}");
        h.shutdown().await;
    })
    .await
}

/// An escalation allowed for the session is one grant; revoking it makes the identical call ask
/// again, whatever the approval cache still holds for it.
#[tokio::test]
async fn revoking_an_escalation_grant_asks_the_same_call_again() {
    local(async {
        let env = TestEnv::new().await;
        let h = read_only_host(&env).await;
        let (allowed, listed, revoked): (String, Vec<String>, String) = eval(
            &h,
            r#"
            local function FETCH() return BASH("curl https://example.com", "network", "fetch") end
            ANSWER(FETCH(), "allow_session")
            local allowed = VOTE(FETCH()).decision
            local listed = RULES("network", true)
            return allowed, listed, VOTE(FETCH()).decision"#,
        )
        .await;
        h.shutdown().await;
        assert_eq!((allowed.as_str(), revoked.as_str()), ("allow", "ask"));
        assert!(!listed.iter().any(|label| label.contains("curl")), "no row that revokes nothing: {listed:?}");
    })
    .await
}

/// Revoking the last granted host leaves no network grant behind: an empty one would still be
/// announced to the model and narrow later sandboxes.
#[tokio::test]
async fn revoking_the_last_host_leaves_no_network_grant() {
    local(async {
        let env = TestEnv::new().await;
        let h = read_only_host(&env).await;
        let (gone, writes): (bool, usize) = eval(
            &h,
            r#"
            ANSWER(BASH("curl https://example.com", "network:example.com", "fetch"), "allow_session")
            ANSWER(BASH("touch a", "write:.", "write"), "allow_session")
            RULES("network example.com", true)
            local g = P:grants()
            return g.network == nil, #g.write"#,
        )
        .await;
        h.shutdown().await;
        assert!(gone);
        assert_eq!(writes, 1, "the other grant is kept");
    })
    .await
}

/// An approval for a scope that was already allowed adds no grant, so its own row is the only way
/// to revoke it: it still gets past a rule that asks.
#[tokio::test]
async fn revoking_an_approval_that_added_no_grant_asks_again() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(
            &env,
            true,
            json!({ "preset": "auto", "accept_partial": ["fs_protect"],
                    "rules": [{ "argv": ["git", "push"], "decision": "prompt" }] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h, VOTE).await;
        exec(&h, RULES).await;
        exec(&h, ANSWER).await;
        let (allowed, revoked): (String, String) = eval(
            &h,
            r#"
            local function CALL() return BASH("git push origin x", "workspace-write", "push") end
            ANSWER(CALL(), "allow_session")
            local allowed = VOTE(CALL()).decision
            RULES("git push origin x", true)
            return allowed, VOTE(CALL()).decision"#,
        )
        .await;
        h.shutdown().await;
        assert_eq!((allowed.as_str(), revoked.as_str()), ("allow", "ask"));
    })
    .await
}

/// The approval that came with a revoked grant must not come back to life, past a rule that asks,
/// when a later grant covers the same access.
#[tokio::test]
async fn a_revoked_grant_stays_revoked_when_a_wider_one_follows() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(
            &env,
            true,
            json!({ "preset": "read-only", "accept_partial": ["fs_protect"],
                    "rules": [{ "argv": ["git", "push"], "decision": "prompt" }] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h, VOTE).await;
        exec(&h, RULES).await;
        exec(&h, ANSWER).await;
        let (allowed, revoked, wider): (String, String, String) = eval(
            &h,
            r#"
            local function PUSH() return BASH("git push origin x", "network:example.com", "push") end
            ANSWER(PUSH(), "allow_session")
            local allowed = VOTE(PUSH()).decision
            RULES("network example.com", true)
            local revoked = VOTE(PUSH()).decision
            ANSWER(BASH("curl https://example.org", "network", "fetch"), "allow_session")
            return allowed, revoked, VOTE(PUSH()).decision"#,
        )
        .await;
        // without network control read-only asks before every shell command, approved or not
        let approved = if net_controlled(&h).await { "allow" } else { "ask" };
        h.shutdown().await;
        assert_eq!((allowed.as_str(), revoked.as_str(), wider.as_str()), (approved, "ask", "ask"));
    })
    .await
}
