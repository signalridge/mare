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
