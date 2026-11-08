//! The built-in `permissions` plugin (SPEC §5.9): presets → sandbox + approval, untrusted
//! projects, confirmations, session approvals, argv prefix rules, unconfined tools, sub-agents,
//! headless and the disabled plugin. One focused test per behavior.
#![cfg(unix)]

use crate::common::*;
use mare_shared::ui::Mode;
use serde_json::{Value, json};

/// a host with the permissions plugin enabled; `trusted` = project trust (SPEC §3.3)
async fn host(env: &TestEnv, trusted: bool, opts: Value, args: Value) -> std::sync::Arc<mare_host::Host> {
    let mut b = env
        .host()
        .config(json!({ "plugins": { "permissions": merge_into(json!({ "enabled": true }), opts) } }))
        .args(args);
    b.opts.project_trusted = trusted;
    let h = b.build().await;
    expose(&h);
    global(&h, "P", h.service_table("permissions").unwrap());
    h
}

fn merge_into(mut a: Value, b: Value) -> Value {
    merge(&mut a, b);
    a
}

/// the vote for a call through the real `tool/before` dispatch
const VOTE: &str = r#"
    function VOTE(call, info) return C:policy("tool/before", call, info or { side_effect = "external" }) end
    function BASH(cmd, scope, why)
        return { id = "c" .. math.random(1e9), name = "bash",
                 arguments = { command = cmd, sandbox_permissions = scope, justification = why } }
    end
"#;

#[tokio::test]
async fn presets_map_to_sandbox_levels_and_badges() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        let (p0, l0, p1, l1, labels): (String, String, String, String, Vec<String>) = eval(
            &h,
            r#"
            local labels = {}
            C:on("permission/changed", function(ev) labels[#labels + 1] = ev.label end)
            local p0, l0 = P:preset(), mare.proc.sandbox.current().level
            P:set(nil, "read-only")
            local p1, l1 = P:preset(), mare.proc.sandbox.current().level
            P:set(nil, "full-access")
            assert(mare.proc.sandbox.current() == nil, "full access has no sandbox")
            return p0, l0, p1, l1, labels
            "#,
        )
        .await;
        assert_eq!((p0.as_str(), l0.as_str()), ("auto", "workspace-write"));
        assert_eq!((p1.as_str(), l1.as_str()), ("read-only", "read-only"));
        assert_eq!(labels, ["READ", "FULL"]);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn untrusted_project_starts_read_only_unless_the_cli_says_otherwise() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, false, json!({ "preset": "full-access" }), json!({ "no_session": true })).await;
        assert_eq!(eval::<String>(&h, "return P:preset()").await, "read-only");
        h.shutdown().await;
        let h = host(&env, false, json!({}), json!({ "no_session": true, "permission": "full-access" })).await;
        assert_eq!(eval::<String>(&h, "return P:preset()").await, "full-access");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn first_switch_to_full_access_is_confirmed_once() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        let asked: i64 = eval(
            &h,
            r#"
            local n = 0
            mare.ui.connected = function() return true end
            mare.ui.confirm = function() n = n + 1 return true end
            assert(P:set(nil, "full-access", { confirm = true }))
            P:set(nil, "auto")
            assert(P:set(nil, "full-access", { confirm = true }))
            return n
            "#,
        )
        .await;
        assert_eq!(asked, 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn allow_session_skips_the_next_identical_request() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({ "network": false }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (first, second, other): (String, String, String) = eval(
            &h,
            r#"
            local c1 = BASH("git fetch origin", "network", "fetch the branch")
            local first = VOTE(c1).decision
            C:emit("tool/approval-result", { call = c1, decision = "allow_session" })
            local second = VOTE(BASH("git fetch upstream", "network", "again")).decision
            local other = VOTE(BASH("curl example.com", "network", "different command")).decision
            return first, second, other
            "#,
        )
        .await;
        assert_eq!((first.as_str(), second.as_str(), other.as_str()), ("ask", "allow", "ask"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn always_allow_persists_an_argv_prefix_rule() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let first: String = eval(
            &h,
            r#"
            local c = BASH("git push origin main", "all", "publish the branch")
            local v = VOTE(c)
            assert(v.amendment and v.amendment.argv[1] == "git" and v.amendment.argv[2] == "push", "rule offered")
            C:emit("tool/approval-result", { call = c, decision = "allow_amend", amendment = v.amendment })
            return v.decision
            "#,
        )
        .await;
        assert_eq!(first, "ask");
        h.shutdown().await;
        // a new session: the rule comes from <state>/permissions.json and matches on argv
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (d, unsandboxed): (String, bool) = eval(
            &h,
            r#"local v = VOTE(BASH("git   push --force-with-lease", "all", "x")) return v.decision, v.sandbox == false"#,
        )
        .await;
        assert_eq!((d.as_str(), unsandboxed), ("allow", true));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn sequences_match_rules_per_segment() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([
            { "argv": ["git", "status"], "decision": "allow", "scope": "all" },
            { "argv": ["cargo", "test"], "decision": "allow", "scope": "all" },
        ]);
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (both, partial, reason): (String, String, String) = eval(
            &h,
            r#"local p = VOTE(BASH("git status && rm -rf ~", "all", "x"))
               return VOTE(BASH("git status && cargo test -p x", "all", "x")).decision, p.decision, p.reason"#,
        )
        .await;
        assert_eq!((both.as_str(), partial.as_str()), ("allow", "ask"));
        assert!(reason.contains("✓ git status") && reason.contains("&& ✗ rm -rf ~"), "{reason}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unanalyzable_commands_never_match_allow_rules() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([
            { "argv": ["git", "status"], "decision": "allow", "scope": "all" },
            { "argv": ["git", "push"], "decision": "forbidden" },
        ]);
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (subst, nested, sink, dodge, why): (String, String, String, String, String) = eval(
            &h,
            r#"local d = VOTE(BASH("git push $(echo origin)", "all", "x"))
               return VOTE(BASH("git status $(whoami)", "all", "x")).decision,
                      VOTE(BASH("bash -lc 'git status'", "all", "x")).decision,
                      VOTE(BASH("git status > /dev/null", "all", "x")).decision,
                      d.decision, d.reason"#,
        )
        .await;
        assert_eq!((subst.as_str(), nested.as_str(), sink.as_str()), ("ask", "allow", "allow"));
        // a forbidden command hidden behind unanalyzable syntax still asks (never allowed)
        assert_eq!(dodge, "ask");
        assert!(why.contains("not analyzable: command substitution"), "{why}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn deny_args_exclude_a_rule() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([{ "argv": ["git"], "decision": "allow", "scope": "all", "deny_args": ["-c"] }]);
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (plain, with_c): (String, String) = eval(
            &h,
            r#"return VOTE(BASH("git status", "all", "x")).decision,
                      VOTE(BASH("git -c core.hooksPath=/tmp/h commit", "all", "x")).decision"#,
        )
        .await;
        assert_eq!((plain.as_str(), with_c.as_str()), ("allow", "ask"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unconfined_tools_need_approval_in_auto() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (d, reason): (String, String) = eval(
            &h,
            r#"local v = VOTE({ id = "m1", name = "mcp_search", arguments = {} }, { side_effect = "external", unconfined = true })
               return v.decision, v.reason"#,
        )
        .await;
        assert_eq!(d, "ask");
        assert!(reason.contains("not confined by the local sandbox"), "{reason}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn sub_agent_cannot_widen_the_inherited_preset() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "no_session": true, "permission": "full-access", "permission_ceiling": "read-only" }));
        b.opts.mode = Mode::Child;
        b.opts.project_trusted = true;
        let h = b.build().await;
        global(&h, "P", h.service_table("permissions").unwrap());
        let (preset, err): (String, String) = eval(&h, r#"local _, e = P:set(nil, "auto") return P:preset(), e"#).await;
        assert_eq!(preset, "read-only");
        assert!(err.contains("can't widen"), "{err}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn headless_denies_what_would_need_approval() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "x.txt", "content": "hi" } }] },
            { "text": "done" }
        ]);
        let mut b = env.host().faux(script).config(json!({ "plugins": { "permissions": { "enabled": true } } }));
        b = b.args(json!({ "no_session": true }));
        let h = b.build().await; // untrusted → read-only: the write asks, nobody can answer
        expose(&h);
        h.prompt("write it", json!({})).await.unwrap();
        let results = tool_results(&h).await;
        assert!(results.contains("Tool call denied"), "{results}");
        assert!(!env.cwd.join("x.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn targeted_hint_only_with_sandbox_evidence() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        let (with, without): (String, String) = eval(
            &h,
            r#"
            local call = { name = "bash", arguments = { command = "touch /etc/x" } }
            local a = C:waterfall("tool/after", { content = "touch: /etc/x: Operation not permitted", is_error = true,
                details = { sandbox_denials = { { sandbox_denied = "write", path = "/etc/x" } } } }, call)
            local b = C:waterfall("tool/after", { content = "make: *** [all] Error 2", is_error = true }, call)
            return a.content, b.content
            "#,
        )
        .await;
        assert!(with.contains(r#"sandbox_permissions = "write:/etc""#), "{with}");
        assert!(with.contains("check the actual state"), "{with}");
        assert!(!without.contains("sandbox"), "{without}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn disabled_plugin_means_full_access() {
    local(async {
        let env = TestEnv::new().await;
        // the shared builder turns the plugin off: no service, no sandbox
        let h = env.host().no_session().build().await;
        assert!(h.service_table("permissions").is_none());
        assert!(eval::<bool>(&h, "return mare.proc.sandbox.current() == nil").await);
        h.shutdown().await;
    })
    .await
}
