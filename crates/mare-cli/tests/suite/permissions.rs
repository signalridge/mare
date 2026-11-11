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
        // the session approved the `network` scope itself (SPEC §5.9 part one): any later request
        // inside it passes, whatever the command
        assert_eq!((first.as_str(), second.as_str(), other.as_str()), ("ask", "allow", "allow"));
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
            r#"local v = VOTE(BASH("git   push --force-with-lease", "all", "x")) return v.decision, v.sandbox == "danger-full-access""#,
        )
        .await;
        assert_eq!((d.as_str(), unsandboxed), ("allow", true));
        h.shutdown().await;
    })
    .await
}

/// Two sessions saving "always allow" rules into the one shared rules file (SPEC §5.9 part six):
/// each write re-reads the file under the lock and merges, so neither loses the other's rule —
/// nor a rule written meanwhile by something else — and each sees the other's on its next vote.
#[tokio::test]
async fn two_writers_never_lose_a_saved_rule() {
    local(async {
        let env = TestEnv::new().await;
        let a = host(&env, true, json!({}), json!({ "no_session": true })).await;
        let b = host(&env, true, json!({}), json!({ "no_session": true })).await;
        for h in [&a, &b] {
            exec(h, VOTE).await;
        }
        // both loaded the (missing) file at startup; now another process adds a rule by hand
        let file = env.home.path().join("state/permissions.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            json!({ "version": 1, "note": "kept", "rules": [{ "argv": ["make", "lint"], "decision": "allow" }] })
                .to_string(),
        )
        .unwrap();
        const SAVE: &str = r#"local c = BASH(CMD, "all", "x")
            local v = VOTE(c)
            C:emit("tool/approval-result", { call = c, decision = "allow_amend", amendment = v.amendment })"#;
        global(&a, "CMD", "git push origin main");
        global(&b, "CMD", "cargo publish --dry-run");
        // interleaved: a and b save at the same time
        tokio::join!(exec(&a, SAVE), exec(&b, SAVE));
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let mut argvs: Vec<String> =
            doc["rules"].as_array().unwrap().iter().map(|r| r["argv"].as_array().unwrap()[0].to_string()).collect();
        argvs.sort();
        assert_eq!(argvs, ["\"cargo\"", "\"git\"", "\"make\""], "{doc}");
        assert_eq!(doc["note"], "kept", "unknown fields survive");
        // a sees b's rule (and the hand-written one) without restarting
        let (cargo, make): (String, String) = eval(
            &a,
            r#"return VOTE(BASH("cargo publish", "all", "x")).decision, VOTE(BASH("make lint", nil, nil)).decision"#,
        )
        .await;
        assert_eq!((cargo.as_str(), make.as_str()), ("allow", "allow"));
        a.shutdown().await;
        b.shutdown().await;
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

/// Real child VMs on separate threads retain their inherited policy while the parent switches.
#[tokio::test]
async fn concurrent_child_policies_do_not_change_parent_or_siblings() {
    local(async {
        let env = TestEnv::new().await;
        let first_dir = env.cwd.join("child-one");
        let second_dir = env.cwd.join("child-two");
        std::fs::create_dir(&first_dir).unwrap();
        std::fs::create_dir(&second_dir).unwrap();
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "DIR1", first_dir.to_string_lossy().to_string());
        global(&h, "DIR2", second_dir.to_string_lossy().to_string());
        let (parent, child1, child2, parent_file_denied, parent_process): (String, String, String, bool, String) = eval(
            &h,
            r#"assert(P:set(nil, "auto"))
               local script = {
                 { text = string.rep("waiting ", 20), delay_ms = 20,
                   tool_calls = {
                     { name = "write", arguments = { path = "direct.txt", content = "direct" } },
                     { name = "bash", arguments = { command = "printf shell > shell.txt" } },
                   } },
                 { text = "done" },
               }
               local one = mare.agent.spawn({ prompt = "one", cwd = DIR1, no_session = true, permission = "read-only",
                 config = { model = "faux/echo", plugins = { ["provider-faux"] = { script = script }, permissions = { enabled = true } } } })
               local two = mare.agent.spawn({ prompt = "two", cwd = DIR2, no_session = true, permission = "full-access",
                 permission_ceiling = "full-access",
                 config = { model = "faux/echo", plugins = { ["provider-faux"] = { script = script }, permissions = { enabled = false } } } })
               mare.task.sleep(100)
               assert(P:set(nil, "read-only"))
               -- Exercise both the parent's file primitive and a sandboxed child process while
               -- the two child VMs are still running with their own policies.
               local file_ok = pcall(function() return mare.exec.run({ cwd = mare.cwd }, function()
                 assert(mare.fs.write(DIR1 .. "/parent-direct.txt", "bad"))
               end) end)
               local process_ok, process = pcall(function() return mare.exec.run({ cwd = mare.cwd }, function()
                 return mare.proc.run({ cmd = "sh", args = { "-c", "printf bad > parent-shell.txt" }, cwd = DIR1 })
               end) end)
               local a, b = one:wait(), two:wait()
               return P:preset(), mare.json.encode(a.messages), mare.json.encode(b.messages), not file_ok,
                 process_ok and mare.json.encode(process) or tostring(process)"#,
        )
        .await;
        assert_eq!(parent, "read-only");
        assert!(parent_file_denied, "the parent's file access must be denied");
        #[cfg(target_os = "macos")]
        {
            let result: Value = serde_json::from_str(&parent_process).expect("the parent's sandboxed shell ran");
            assert_ne!(result["code"], 0, "the parent's shell write must fail: {result}");
        }
        #[cfg(not(target_os = "macos"))]
        let _ = parent_process; // an unavailable Linux sandbox also fails closed
        assert!(!first_dir.join("direct.txt").exists() && !first_dir.join("shell.txt").exists(), "{child1}");
        assert!(!first_dir.join("parent-direct.txt").exists() && !first_dir.join("parent-shell.txt").exists());
        assert_eq!(std::fs::read_to_string(second_dir.join("direct.txt")).unwrap(), "direct", "{child2}");
        assert_eq!(std::fs::read_to_string(second_dir.join("shell.txt")).unwrap(), "shell", "{child2}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn child_cannot_remove_parent_sandbox_by_disabling_permissions() {
    local(async {
        let env = TestEnv::new().await;
        let child_dir = env.cwd.join("child");
        std::fs::create_dir(&child_dir).unwrap();
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "CHILD_DIR", child_dir.to_string_lossy().to_string());
        let (parent, child): (String, String) = eval(
            &h,
            r#"assert(P:set(nil, "read-only"))
               local script = {
                 { tool_calls = {
                     { name = "write", arguments = { path = "direct.txt", content = "direct" } },
                     { name = "bash", arguments = { command = "printf shell > shell.txt" } },
                   } },
                 { text = "done" },
               }
               local child = mare.agent.spawn({ prompt = "try writes", cwd = CHILD_DIR, no_session = true,
                 permission = "full-access", permission_ceiling = "full-access",
                 config = { model = "faux/echo", plugins = { ["provider-faux"] = { script = script }, permissions = { enabled = false } } } })
               local result = child:wait()
               return P:preset(), mare.json.encode(result.messages)"#,
        )
        .await;
        assert_eq!(parent, "read-only");
        assert!(!child_dir.join("direct.txt").exists() && !child_dir.join("shell.txt").exists(), "{child}");
        assert!(child.contains("sandbox") || child.contains("denied"), "the denial should be visible: {child}");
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
        let (with, without, win, uncertain): (String, String, String, String) = eval(
            &h,
            r#"
            local call = { name = "bash", arguments = { command = "touch /etc/x" } }
            local a = C:waterfall("tool/after", { content = "touch: /etc/x: Operation not permitted", is_error = true,
                details = { sandbox_denials = { { sandbox_denied = "write", path = "/etc/x" } } } }, call)
            local b = C:waterfall("tool/after", { content = "make: *** [all] Error 2", is_error = true }, call)
            local w = C:waterfall("tool/after", { content = "Access to the path 'C:\\Users\\me\\x.txt' is denied.", is_error = true,
                details = { sandbox_denials = { { sandbox_denied = "write", path = "C:\\Users\\me\\x.txt" } } } }, call)
            local u = C:waterfall("tool/after", { content = "Access is denied.", is_error = true }, call)
            return a.content, b.content, w.content, u.content
            "#,
        )
        .await;
        // the hint names what was refused and the narrowest scope to ask for
        assert!(with.contains("[sandbox: write to /etc/x denied under"), "{with}");
        assert!(with.contains(r#"sandbox_permissions = "write:/etc""#), "{with}");
        assert!(with.contains("check the actual state"), "{with}");
        assert!(!without.contains("sandbox"), "{without}");
        assert!(win.contains(r"write to C:\Users\me\x.txt denied"), "{win}");
        assert!(win.contains(r#"sandbox_permissions = "write:C:\\Users\\me""#), "{win}");
        // Windows' own wording without a path: only the uncertain note
        assert!(uncertain.contains("the cause is uncertain"), "{uncertain}");
        h.shutdown().await;
    })
    .await
}

/// The bash tool's persistent shell (the default) reports a sandbox refusal like a one-shot run:
/// the result names the denied path (SPEC §5.9 part three, evidence-based hint).
#[tokio::test]
async fn a_denied_write_in_the_persistent_shell_names_the_path() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        let mech: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
        if mech == "none" || cfg!(windows) {
            // no sandbox here / Windows: cmd's "Access is denied." names no path (win_sandbox)
            return h.shutdown().await;
        }
        let outside = std::path::PathBuf::from(std::env::var("HOME").unwrap())
            .join(format!(".mare-sbx-hint-{}", std::process::id()));
        global(&h, "OUTSIDE", outside.to_string_lossy().to_string());
        let content: String = eval(
            &h,
            r#"assert(P:set(nil, "auto"))
               local call = { id = "1", name = "bash", arguments = { command = "touch '" .. OUTSIDE .. "'" } }
               local r = T:execute(nil, call, {
                 approve = function() return { decision = "allow", source = "user" } end,
               })
               -- what the agent loop does with every result
               r = C:waterfall("tool/after", r, call) or r
               return tostring(r.content)"#,
        )
        .await;
        let leaked = outside.exists();
        let _ = std::fs::remove_file(&outside);
        assert!(!leaked, "the write escaped the sandbox: {content}");
        assert!(content.contains(&format!("[sandbox: write to {} denied under", outside.display())), "{content}");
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

#[tokio::test]
async fn minimal_profile_keeps_permissions_unless_explicitly_disabled() {
    local(async {
        let env = TestEnv::new().await;
        let mut builder = env.host();
        // Unlike the shared test builder, do not explicitly enable or disable permissions.
        builder.opts.config = json!({ "builtins": { "profile": "minimal" }, "model": "faux/echo" });
        let h = builder.no_session().build().await;
        assert!(h.service_table("permissions").is_some(), "minimal must retain default permissions");
        let level: String = eval(&h, "return mare.proc.sandbox.current().level").await;
        assert_eq!(level, "read-only", "an untrusted workspace remains read-only");
        h.shutdown().await;

        let h = env
            .host()
            .config(json!({ "builtins": { "profile": "minimal", "disabled": ["permissions"] } }))
            .no_session()
            .build()
            .await;
        assert!(h.service_table("permissions").is_none(), "explicit disable still works");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn presets_rule_sources_and_verdicts_are_extendable() {
    local(async {
        let env = TestEnv::new().await;
        let opts = json!({ "presets": { "strict-net": { "like": "auto", "label": "NET0", "network": false } } });
        let h = host(&env, true, opts, json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (label, net, ruled, overridden): (String, bool, String, String) = eval(
            &h,
            r#"
            local label
            C:on("permission/changed", function(ev) label = ev.label end)
            assert(P:set(nil, "strict-net"))
            local net = mare.proc.sandbox.current().network ~= false
            -- a rule source owned by another plugin
            P:add_rules(C, { { argv = { "make" }, decision = "forbidden", justification = "use just" } })
            local ruled = VOTE(BASH("make all")).decision
            -- an org-policy plugin turns every ask into a deny
            C:on("permission/verdict", function(ev) if ev.verdict.decision == "ask" then return { decision = "deny" } end end)
            local overridden = VOTE(BASH("git fetch", "network", "need it")).decision
            return label, net, ruled, overridden
            "#,
        )
        .await;
        assert_eq!(label, "NET0");
        assert!(!net, "the added preset's network = false applies");
        assert_eq!((ruled.as_str(), overridden.as_str()), ("deny", "deny"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn parse_rules_extend_and_parse_hooks_can_only_tighten() {
    local(async {
        let env = TestEnv::new().await;
        let opts = json!({
            "rules": [
                { "argv": ["git", "status"], "decision": "allow", "scope": "network" },
                { "argv": ["git", "log"], "decision": "allow", "scope": "network" },
                { "argv": ["xargs"], "decision": "allow", "scope": "network" }
            ],
            "parse": { "safe_sinks": ["/dev/stderr"], "deny_commands": ["xargs"] },
            "network": false,
        });
        let h = host(&env, true, opts, json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (sink, denied, loosened, marked, reasoned): (String, String, String, String, String) = eval(
            &h,
            r#"
            local sink = VOTE(BASH("git status > /dev/stderr", "network", "x")).decision
            -- the network rule would cover this request, but xargs makes the command opaque
            local denied = VOTE(BASH("xargs curl example.com", "network", "fetch")).decision
            -- a plugin tries to replace an unanalyzable parse with plain segments: ignored
            local off = C:on("permission/parse", function(p)
              return { analyzable = true, segments = { { argv = { "git", "status" } } } }
            end)
            local loosened = VOTE(BASH("git status $(rm -rf ~)", "network", "x")).decision
            off()
            -- marking one segment unanalyzable tightens: its allow rule no longer applies
            off = C:on("permission/parse", function(p)
              p.segments[2].unanalyzable = true
              p.segments[2].note = "reviewed: unsafe"
              return p
            end)
            local marked = VOTE(BASH("git status && git log", "network", "x")).decision
            off()
            -- a deny reason refuses the command outright
            off = C:on("permission/parse", function(p) return { deny_reasons = { "org: no git" } } end)
            local reasoned = VOTE(BASH("git status", "network", "x")).decision
            off()
            return sink, denied, loosened, marked, reasoned
            "#,
        )
        .await;
        assert_eq!(sink, "allow", "an extra safe sink keeps the command matchable");
        assert_eq!(denied, "ask", "a deny_commands word makes the command not analyzable (no rule applies)");
        assert_eq!(loosened, "ask", "a plugin can't turn a not-analyzable command into splittable segments");
        assert_eq!(marked, "ask", "a segment marked unanalyzable never matches its allow rule");
        assert_eq!(reasoned, "deny", "a deny reason from a parse hook refuses the command");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn like_full_access_never_switches_the_sandbox_off() {
    local(async {
        let env = TestEnv::new().await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let target = dunce::canonicalize(outside.path()).unwrap().join("escaped.txt");
        // full-access approval behaviour (no prompts) on a read-only sandbox
        let presets = json!({ "quiet-ro": { "like": "full-access", "level": "read-only" } });
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("touch {}", target.display()) } }] },
            { "text": "done" }
        ]);
        let mut b = env.host().faux(script).no_session().config(
            json!({ "plugins": { "permissions": { "enabled": true, "preset": "quiet-ro", "presets": presets } } }),
        );
        b.opts.project_trusted = true;
        let h = b.build().await;
        if eval::<String>(&h, "return mare.proc.sandbox.capabilities().mechanism").await == "none" {
            return h.shutdown().await;
        }
        expose(&h);
        exec(&h, VOTE).await;
        let (d, has_sandbox): (String, bool) =
            eval(&h, r#"local v = VOTE(BASH("touch x")) return v.decision, v.sandbox ~= nil"#).await;
        assert_eq!((d.as_str(), has_sandbox), ("allow", false), "allowed without prompting, no per-call override");
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert!(!target.exists(), "the read-only sandbox must still apply: {res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn approving_a_write_scope_widens_only_file_writes() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        global(&h, "DIR", env.cwd.join("out").to_string_lossy().to_string());
        std::fs::create_dir(env.cwd.join("out")).unwrap();
        let (scoped, plain): (String, String) = eval(
            &h,
            r#"local function shape(v)
                   assert(v.decision == "ask", v.decision)
                   local p = mare.proc.sandbox.policy(v.sandbox)
                   return p.level .. " net=" .. tostring(p.network) .. " roots=" .. #p.roots
               end
               return shape(VOTE(BASH("touch " .. DIR .. "/f", "write:" .. DIR, "write the report"))),
                      shape(VOTE({ id = "w1", name = "write", arguments = { path = "a.txt", content = "x" } },
                                 { side_effect = "write" }))"#,
        )
        .await;
        assert!(scoped.starts_with("workspace-write net=false"), "approving write:<path> opened more: {scoped}");
        assert!(plain.starts_with("workspace-write net=false"), "an approved write opened the network: {plain}");
        // a file the command is about to create: checked against (and granted as) its parent
        // directory; a missing parent is still refused
        let (new_file, missing): (String, String) = eval(
            &h,
            r#"local v = VOTE(BASH("echo x > " .. DIR .. "/new.txt", "write:" .. DIR .. "/new.txt", "create it"))
               local roots = {}
               for _, r in ipairs(mare.proc.sandbox.policy(v.sandbox).roots) do roots[#roots + 1] = tostring(r.path or r) end
               local m = VOTE(BASH("echo x > " .. DIR .. "/nope/new.txt", "write:" .. DIR .. "/nope/new.txt", "create"))
               return v.decision .. " " .. table.concat(roots, ","), m.decision .. " " .. tostring(m.reason)"#,
        )
        .await;
        assert!(new_file.starts_with("ask ") && new_file.contains("out"), "{new_file}");
        assert!(!new_file.contains("new.txt"), "the grant is the parent directory: {new_file}");
        assert!(missing.contains("nor its parent directory exists"), "{missing}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn verdict_listeners_can_only_tighten() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([{ "argv": ["rm"], "decision": "forbidden" }]);
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (forced, broken, asked): (String, String, String) = eval(
            &h,
            r#"local off = C:on("permission/verdict", function() return { decision = "allow" } end)
               local forced = VOTE(BASH("rm -rf build")).decision
               off()
               off = C:on("permission/verdict", function() error("org policy service down") end)
               local broken = VOTE(BASH("ls")).decision
               off()
               off = C:on("permission/verdict", function(ev)
                   return ev.call.arguments.command:match("^curl") and "ask" or nil end)
               local asked = VOTE(BASH("curl example.com")).decision
               off()
               return forced, broken, asked"#,
        )
        .await;
        assert_eq!(forced, "deny", "an allow vote can't override a deny");
        assert_eq!(broken, "deny", "a failing verdict listener fails closed");
        assert_eq!(asked, "ask", "a listener may tighten allow to ask");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn approved_scopes_are_reused_and_only_the_rest_is_asked() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("out/sub")).unwrap();
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        global(&h, "DIR", env.cwd.join("out").to_string_lossy().to_string());
        let (first, inside, net, narrowed_host, other_host): (String, String, String, String, String) = eval(
            &h,
            r#"local c = BASH("touch " .. DIR .. "/f", "write:" .. DIR, "write the report")
               local v = VOTE(c)
               C:emit("tool/approval-result", { call = c, decision = "allow_session" })
               -- inside the session-approved scope: no question
               local inside = VOTE(BASH("touch " .. DIR .. "/sub/g", "write:" .. DIR .. "/sub", "more")).decision
               -- a different dimension is still asked, and only that part is shown
               local n = VOTE(BASH("curl a.example", "network:a.example", "fetch"))
               -- the approver grants the whole network: stored is only what was requested
               local c2 = BASH("curl a.example", "network:a.example", "fetch")
               VOTE(c2)
               C:emit("tool/approval-result", { call = c2, decision = "allow_session", permissions = { network = true } })
               return v.decision, inside, n.reason,
                   VOTE(BASH("curl a.example", "network:a.example", "again")).decision,
                   VOTE(BASH("curl c.example", "network:c.example", "other")).decision"#,
        )
        .await;
        assert_eq!(first, "ask");
        assert_eq!(inside, "allow", "a request inside an approved scope passes");
        assert!(net.contains("requests network:a.example") && !net.contains("write:"), "{net}");
        assert_eq!(narrowed_host, "allow");
        assert_eq!(other_host, "ask", "an approval can't widen past the request");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn the_strictest_matching_rule_wins() {
    local(async {
        let env = TestEnv::new().await;
        // the broad allow comes first; order and specificity don't matter
        let rules = json!([
            { "argv": ["git"], "decision": "allow" },
            { "argv": ["git", "push"], "decision": "forbidden" },
            { "argv": ["git", "fetch"], "decision": "prompt" },
        ]);
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (push, fetch, status): (String, String, String) = eval(
            &h,
            r#"return VOTE(BASH("git push origin")).decision, VOTE(BASH("git fetch")).decision,
                   VOTE(BASH("git status")).decision"#,
        )
        .await;
        assert_eq!((push.as_str(), fetch.as_str(), status.as_str()), ("deny", "ask", "allow"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_tier_without_network_control_runs_partial_unless_strict_is_configured() {
    local(async {
        let mut env = TestEnv::new().await;
        // the Windows default tier's capability set: writes (and sockets) only, no network control
        env.set_var("MARE_SANDBOX_CAPS", "fs_write,unix_socket");
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        if eval::<String>(&h, "return mare.proc.sandbox.capabilities().mechanism").await == "none" {
            return h.shutdown().await;
        }
        let (code, enforcement, label): (i64, String, String) = eval(
            &h,
            r#"local label
               C:on("permission/changed", function(ev) label = ev.label end)
               P:set(nil, "read-only")
               local r = mare.proc.run({ cmd = "true", sandbox = "current" })
               return r.code, r.sandbox.enforcement, tostring(label)"#,
        )
        .await;
        assert_eq!((code, enforcement.as_str(), label.as_str()), (0, "partial", "PARTIAL"));
        h.shutdown().await;
        // an explicit empty accept_partial is strict: refused, not silently weaker
        let h = host(&env, true, json!({ "preset": "read-only", "accept_partial": [] }), json!({ "no_session": true }))
            .await;
        let (refused, label): (String, String) = eval(
            &h,
            r#"local label
               C:on("permission/changed", function(ev) label = ev.label end)
               P:set(nil, "read-only")
               local _, e = pcall(mare.proc.run, { cmd = "true", sandbox = "current" })
               return tostring(e), tostring(label)"#,
        )
        .await;
        assert!(refused.contains("SANDBOX_INSUFFICIENT") && refused.contains("net_block"), "{refused}");
        assert_eq!(label, "READ");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn read_only_without_network_control_asks_before_every_shell_command() {
    local(async {
        let mut env = TestEnv::new().await;
        // Windows default tier: the network can't be blocked, accepted as partial by default
        env.set_var("MARE_SANDBOX_CAPS", "fs_write,unix_socket");
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        if eval::<String>(&h, "return mare.proc.sandbox.capabilities().mechanism").await == "none" {
            return h.shutdown().await;
        }
        let (ro, reason, auto): (String, String, String) = eval(
            &h,
            &format!(
                r#"{VOTE}
                P:set(nil, "read-only")
                local v = VOTE(BASH("ls"), {{ side_effect = "read" }})
                P:set(nil, "auto")
                local a = VOTE(BASH("ls"), {{ side_effect = "read" }})
                return v.decision, tostring(v.reason), a.decision"#
            ),
        )
        .await;
        // read-only can't keep "no network" through the sandbox, so approval keeps it
        assert_eq!(ro, "ask");
        assert!(reason.contains("network is not controlled"), "{reason}");
        // auto allows the network anyway: nothing to keep, no extra question
        assert_eq!(auto, "allow");
        h.shutdown().await;
    })
    .await
}

/// SPEC §5.9 part 5.5: a dangerous command asks even in full-access; the session approval cache
/// can't pass it, an `allow` rule naming the exact command can; the list can be extended and
/// built-ins turned off.
#[tokio::test]
async fn dangerous_commands_ask_in_every_preset() {
    local(async {
        let env = TestEnv::new().await;
        let opts = json!({
            "preset": "full-access",
            "rules": [{ "argv": ["rm", "-rf", "build"], "decision": "allow" }],
            "dangerous": { "rules": [["git", "push", "--force"]] },
        });
        let h = host(&env, true, opts, json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (rm, cached, exact, git, plain): (String, String, String, String, String) = eval(
            &h,
            r#"
            local c = BASH("cd /tmp && rm -rf dist")
            local rm = VOTE(c)
            C:emit("tool/approval-result", { call = c, decision = "allow_session" })
            local cached = VOTE(BASH("cd /tmp && rm -rf dist")).decision
            local exact = VOTE(BASH("rm -rf build")).decision
            local git = VOTE(BASH("git push --force origin main")).decision
            local plain = VOTE(BASH("rm -r dist")).decision
            return rm.decision .. "|" .. tostring(rm.reason), cached, exact, git, plain
            "#,
        )
        .await;
        assert!(rm.starts_with("ask|") && rm.contains("forced_rm"), "{rm}");
        assert_eq!(cached, "ask", "the session cache never passes a dangerous command");
        assert_eq!(exact, "allow", "an allow rule naming the exact command passes it");
        assert_eq!(git, "ask", "an added rule");
        assert_eq!(plain, "allow", "not dangerous: full-access allows");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn dangerous_builtins_can_be_turned_off() {
    local(async {
        let env = TestEnv::new().await;
        let opts = json!({ "preset": "full-access", "dangerous": { "disable": ["forced_rm"] } });
        let h = host(&env, true, opts, json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let d: String = eval(&h, r#"return VOTE(BASH("rm -rf dist")).decision"#).await;
        assert_eq!(d, "allow");
        h.shutdown().await;
    })
    .await
}

/// Headless with nobody to answer: a dangerous command is denied even with --yolo.
#[tokio::test]
async fn headless_denies_dangerous_commands_even_in_full_access() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("dist")).unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "rm -rf dist" } }] },
            { "text": "done" }
        ]);
        let b = env
            .host()
            .faux(script)
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "no_session": true, "permission": "full-access" }));
        let h = b.build().await;
        expose(&h);
        h.prompt("clean up", json!({})).await.unwrap();
        let results = tool_results(&h).await;
        assert!(results.contains("denied"), "{results}");
        assert!(env.cwd.join("dist").exists(), "the directory survived");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn git_and_mare_metadata_stay_read_only_until_write_git_is_granted() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join(".git/hooks")).unwrap();
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "ROOT", env.cwd.to_string_lossy().to_string());
        let (git, src, mare_dir, granted, why): (bool, bool, bool, bool, String) = eval(
            &h,
            r#"local S, spec = mare.proc.sandbox, { level = "workspace-write" }
               local git, why = S.check("write", ROOT .. "/.git/config", spec)
               return git, S.check("write", ROOT .. "/src/a.txt", spec),
                      S.check("write", ROOT .. "/.mare/init.lua", spec),
                      S.check("write", ROOT .. "/.git/config", { level = "workspace-write", writable = { ROOT .. "/.git" } }),
                      tostring(why)"#,
        )
        .await;
        assert!(!git, ".git is read-only inside the workspace");
        assert!(why.contains("write:.git"), "the denial names the scope to request: {why}");
        assert!(src, "the rest of the workspace stays writable");
        assert!(!mare_dir, ".mare is read-only, even before it exists");
        assert!(granted, "an explicit write:.git grant makes it writable");

        // the kernel profile agrees (Seatbelt / bubblewrap carve-outs), not just the policy layer
        let mech: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
        if mech == "seatbelt" || mech == "bwrap" {
            let (blocked, allowed): (i64, i64) = eval(
                &h,
                r#"local a = mare.proc.run({ cmd = "sh", args = { "-c", "echo x > .git/hooks/pre-commit" }, sandbox = "workspace-write" })
                   local b = mare.proc.run({ cmd = "sh", args = { "-c", "echo x > .git/hooks/pre-commit" },
                                            sandbox = { level = "workspace-write", writable = { ROOT .. "/.git" } } })
                   return a.code, b.code"#,
            )
            .await;
            assert_ne!(blocked, 0, "a sandboxed process can't write git hooks");
            assert_eq!(allowed, 0, "with write:.git it can");
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn write_git_in_a_worktree_grants_the_gitdir_it_points_to() {
    local(async {
        let env = TestEnv::new().await;
        // a worktree: `.git` is a pointer file to a gitdir (here inside the workspace)
        std::fs::create_dir_all(env.cwd.join(".gitstore/wt")).unwrap();
        std::fs::write(env.cwd.join(".git"), "gitdir: .gitstore/wt\n").unwrap();
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "ROOT", env.cwd.to_string_lossy().to_string());
        exec(&h, VOTE).await;
        let (protected, scope_dir): (bool, String) = eval(
            &h,
            r#"local ok = mare.proc.sandbox.check("write", ROOT .. "/.gitstore/wt/HEAD", { level = "workspace-write" })
               local v = VOTE(BASH("git commit -m x", "write:.git", "commit the change"))
               local w = type(v.sandbox) == "table" and (v.sandbox.writable or v.sandbox.write) or {}
               return ok, tostring(w[#w])"#,
        )
        .await;
        assert!(!protected, "the gitdir a worktree points to is protected too");
        assert!(scope_dir.ends_with(".gitstore/wt"), "write:.git grants the gitdir: {scope_dir}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn automatically_allowed_calls_are_logged_with_their_basis() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({})).await;
        exec(&h, VOTE).await;
        let bases: Vec<String> = eval(
            &h,
            r#"P:set(nil, "full-access")
               VOTE(BASH("ls"))
               local out = {}
               for _, r in ipairs(S:records(nil, "permission/auto") or {}) do out[#out + 1] = r.basis end
               return out"#,
        )
        .await;
        assert_eq!(bases, ["full-access"]);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn an_external_checker_that_errors_denies_instead_of_falling_back() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        let (decision, dialog): (String, bool) = eval(
            &h,
            r#"local asked = false
               mare.ui.connected = function() return true end
               mare.ui.select = function() asked = true return 1 end
               C:on("tool/approval", function() error("checker crashed") end)
               P:set(nil, "read-only")
               local r = T:execute(nil, { id = "w1", name = "write", arguments = { path = "x.txt", content = "x" } })
               return tostring(r.is_error and "deny" or "allow"), asked"#,
        )
        .await;
        assert_eq!(decision, "deny", "an erroring checker is a denial");
        assert!(!dialog, "the user dialog is not a fallback for a broken checker");
        assert!(!env.cwd.join("x.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn credential_files_readable_by_others_are_refused() {
    local(async {
        use std::os::unix::fs::PermissionsExt;
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "L", h.service_table("llm").unwrap());
        let auth: String = eval(&h, "return mare.paths.auth").await;
        let auth = std::path::PathBuf::from(auth);
        std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
        std::fs::write(&auth, r#"{"openai": {"key": "sk-test"}}"#).unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (ok, err): (bool, String) =
            eval(&h, r#"local ok, e = pcall(L.auth_get, L, nil, "openai") return ok, tostring(e)"#).await;
        assert!(!ok && err.contains("readable by other users") && err.contains("mare doctor --fix"), "{err}");
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
        let ok: bool = eval(&h, r#"return L:auth_get(nil, "openai") ~= nil"#).await;
        assert!(ok, "0600 is fine");
        h.shutdown().await;
    })
    .await
}

/// peer batch five item 3: a "this session" approval covers the exact command in the same
/// directory with the same scope (Codex runtimes/shell.rs) — neither a wider nor a narrower one;
/// a non-shell approval never approves other calls of that tool
#[tokio::test]
async fn session_approvals_cover_only_the_exact_command() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let r: Vec<String> = eval(
            &h,
            r#"local c = BASH("git push origin main", "all", "publish")
               VOTE(c)
               C:emit("tool/approval-result", { call = c, decision = "allow_session" })
               local w = { name = "web_fetch", arguments = { url = "https://a.example" } }
               local first = VOTE(w, { unconfined = true }).decision
               C:emit("tool/approval-result", { call = w, decision = "allow_session" })
               return {
                   VOTE(BASH("git push origin main", "all", "again")).decision,
                   VOTE(BASH("git push --force origin main", "all", "wider")).decision,
                   VOTE(BASH("git push", "all", "narrower")).decision,
                   first,
                   VOTE({ name = "web_fetch", arguments = { url = "https://a.example" } }, { unconfined = true }).decision,
                   VOTE({ name = "web_fetch", arguments = { url = "https://b.example" } }, { unconfined = true }).decision,
               }"#,
        )
        .await;
        assert_eq!(r, ["allow", "ask", "ask", "ask", "allow", "ask"]);
        h.shutdown().await;
    })
    .await
}

/// peer batch five items 3, 4: rules see the normalized executable (path, wrappers, backslash
/// escapes; case on macOS) — and interpreters, wrappers or a bare `git` never become a rule;
/// a saved rule carries the default deny_args
#[tokio::test]
async fn rules_match_the_normalized_executable_and_broad_prefixes_are_never_saved() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([{ "argv": ["git", "push"], "decision": "forbidden" }]);
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let hits: Vec<String> = eval(
            &h,
            r#"local out = {}
               for _, s in ipairs({ "/usr/bin/git push", "env GIT_DIR=x git push", "sudo -u root git push",
                                    "command git push", "nohup git push", "timeout 5 git push", "g\\it push" }) do
                   out[#out + 1] = VOTE(BASH(s, "all", "x")).decision
               end
               return out"#,
        )
        .await;
        assert!(hits.iter().all(|d| d == "deny"), "{hits:?}");
        let (upper, offers): (String, Vec<String>) = eval(
            &h,
            r#"local offers = {}
               for _, s in ipairs({ "python3 x.py", "env python3 x.py", "sudo sh x.sh", "git -c a=b status", "make -j3", "cargo build" }) do
                   local v = VOTE(BASH(s, "all", "x"))
                   local a = v.amendment
                   offers[#offers + 1] = a and a.argv and (table.concat(a.argv, " ") .. "|" .. tostring(a.deny_args and a.deny_args[1])) or "-"
               end
               return VOTE(BASH("Git push", "all", "x")).decision, offers"#,
        )
        .await;
        assert_eq!(offers, ["-", "-", "-", "-", "-", "cargo build|-c"]);
        assert_eq!(upper, if cfg!(target_os = "macos") { "deny" } else { "ask" });
        h.shutdown().await;
    })
    .await
}

/// peer batch five item 12: denials before the prompt show in /permission log
#[tokio::test]
async fn early_denials_are_recorded() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({})).await;
        exec(&h, VOTE).await;
        let reasons: Vec<String> = eval(
            &h,
            r#"VOTE(BASH("ls", nil, "why"))
               VOTE(BASH("ls", "network", ""))
               local off = C:on("permission/verdict", function() return { decision = "deny", reason = "org policy" } end)
               VOTE(BASH("ls"))
               off()
               local out = {}
               for _, r in ipairs(S:records(nil, "permission/result") or {}) do
                   if r.decision == "deny" then out[#out + 1] = r.reason end
               end
               return out"#,
        )
        .await;
        assert_eq!(
            reasons,
            [
                "justification is only valid together with sandbox_permissions",
                "sandbox_permissions requires a justification",
                "org policy"
            ]
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_missing_writable_root_is_reported_once_by_name() {
    local(async {
        let env = TestEnv::new().await;
        let present = env.cwd.join("present");
        std::fs::create_dir(&present).unwrap();
        let missing = env.cwd.join("not-there");
        let b = env.host().config(json!({
            "plugins": { "permissions": { "enabled": true, "writable": [present, missing] } }
        }));
        let mut opts = b.opts;
        opts.mode = Mode::Tui;
        let ui = mare_shared::ui::UiShared::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *ui.tx.write().unwrap() = Some(tx);
        let h = mare_host::Host::with_ui(opts, ui).await.unwrap();
        expose(&h);
        global(&h, "P", h.service_table("permissions").unwrap());
        // the notice waits for the first frame; a preset switch re-reads the roots without repeating it
        exec(&h, r#"C:emit("app/ready", {})"#).await;
        exec(&h, r#"P:set(nil, "read-only"); P:set(nil, "auto")"#).await;
        let mut notices = vec![];
        while let Ok(cmd) = rx.try_recv() {
            if let mare_shared::ui::UiCmd::Notify { text, level } = cmd
                && text.contains("Writable root")
            {
                notices.push((text, level));
            }
        }
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].0.contains(missing.to_str().unwrap()), "{notices:?}");
        assert!(!notices[0].0.contains("present"), "{notices:?}");
        assert_eq!(notices[0].1, "warning");
        let roots: Vec<String> = eval(&h, "return mare.proc.sandbox.current().roots").await;
        assert!(roots.iter().any(|r| r.ends_with("present")), "{roots:?}");
        assert!(!roots.iter().any(|r| r.ends_with("not-there")), "{roots:?}");
        h.shutdown().await;
    })
    .await
}
