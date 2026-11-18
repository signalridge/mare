//! Allow and deny rules: matching, persistence, extension points and the audit trail.

use super::*;

#[tokio::test]
async fn allow_session_skips_the_next_identical_request() {
    local(async {
        let env = TestEnv::new().await;
        // This test isolates network-scope session approval. Explicitly accept the separate
        // metadata protection gap on backends that cannot enforce it.
        let h = host(
            &env,
            true,
            json!({ "network": false, "accept_partial": ["fs_protect"] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h, VOTE).await;
        let (first, second, other): (String, String, String) = eval(
            &h,
            r#"
            local c1 = BASH("git fetch origin", "network", "fetch the branch")
            local first = VOTE(c1).decision
            C.cordis:get("bus"):emit("pipeline/approval-decided", { call = c1, decision = "allow_session" })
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

/// A prompt rule may still be approved for the current session (pre-S1 behavior).
#[tokio::test]
async fn a_prompt_rule_respects_an_existing_session_approval() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([{ "argv": ["git", "push"], "decision": "prompt" }]);
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (first, again): (String, String) = eval(
            &h,
            r#"
            local call = BASH("git push", "all", "test")
            local first = VOTE(call).decision
            C.cordis:get("bus"):emit("pipeline/approval-decided", { call = call, decision = "allow_session" })
            return first, VOTE(BASH("git push", "all", "test")).decision"#,
        )
        .await;
        assert_eq!((first.as_str(), again.as_str()), ("ask", "allow"));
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
            C.cordis:get("bus"):emit("pipeline/approval-decided", { call = c, decision = "allow_amend", amendment = v.amendment })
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
        let a = host(&env, true, json!({ "accept_partial": ["fs_protect"] }), json!({ "no_session": true })).await;
        let b = host(&env, true, json!({ "accept_partial": ["fs_protect"] }), json!({ "no_session": true })).await;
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
            C.cordis:get("bus"):emit("pipeline/approval-decided", { call = c, decision = "allow_amend", amendment = v.amendment })"#;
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
async fn approval_and_saved_rule_use_the_command_working_directory() {
    local(async {
        let env = TestEnv::new().await;
        let sub = env.cwd.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        global(&h, "SUB", sub.to_string_lossy().to_string());
        let (reason, displayed_cwd, saved, inside, outside): (String, String, String, String, String) = eval(
            &h,
            r#"
            local c = BASH("git push origin main", "all", "test")
            c.cwd = SUB
            local v = VOTE(c)
            C.cordis:get("bus"):emit("pipeline/approval-decided", { call = c, decision = "allow_amend", amendment = v.amendment })
            local inside, outside = BASH("git push", "all", "test"), BASH("git push", "all", "test")
            inside.cwd, outside.cwd = SUB, mare.cwd
            return v.reason, mare.ui.display_path(SUB), v.amendment.cwd, VOTE(inside).decision, VOTE(outside).decision"#,
        )
        .await;
        assert!(reason.contains(&format!(" · cwd {displayed_cwd}")), "{reason}");
        assert_eq!(saved, sub.to_string_lossy());
        assert_eq!((inside.as_str(), outside.as_str()), ("allow", "ask"));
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
            r#"local p = VOTE(BASH("git status && rm -rf /tmp/x", "all", "x"))
               return VOTE(BASH("git status && cargo test -p x", "all", "x")).decision, p.decision, p.reason"#,
        )
        .await;
        assert_eq!((both.as_str(), partial.as_str()), ("allow", "ask"));
        // (`rm -rf ~` would not be analyzable: `~` is not the argv the shell runs)
        assert!(reason.contains("✓ git status") && reason.contains("&& ✗ rm -rf /tmp/x"), "{reason}");
        h.shutdown().await;
    })
    .await
}

/// Allow rules cannot be borrowed by wrappers that change execution or its environment.
#[tokio::test]
async fn wrapped_commands_do_not_borrow_allow_rules_and_denies_still_match() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([
            { "argv": ["git", "status"], "decision": "allow", "scope": "all" },
            { "argv": ["git", "push"], "decision": "forbidden" },
            { "argv": ["sudo", "git", "config"], "decision": "forbidden" },
        ]);
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (ordinary, wrapped, denied, dynamic, wrapper_rule): (String, String, String, String, String) = eval(
            &h,
            r#"
            local function verdict(command) return VOTE(BASH(command, "all", "test")).decision end
            local a = {}
            for _, command in ipairs({
                "env -S 'sh -c id' git status", "env PATH=/tmp/evil git status",
                "env -C /tmp git status", "sudo git status", "xargs git status",
                "bash -lc 'git status'",
            }) do a[#a + 1] = verdict(command) end
            return verdict("git status"), table.concat(a, ","), verdict("sudo --user nobody git push"),
                   verdict("/usr/bin/git push $(echo origin)"), verdict("sudo git config")"#,
        )
        .await;
        assert_eq!(ordinary, "allow");
        assert_eq!(wrapped, "ask,ask,ask,ask,ask,ask");
        assert_eq!(denied, "deny");
        assert_eq!(dynamic, "ask");
        assert_eq!(wrapper_rule, "deny", "explicit wrapper denial still applies");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn session_approval_does_not_cross_a_wrapper_or_nested_shell_boundary() {
    local(async {
        let env = TestEnv::new().await;
        // Isolate command-rule proposals from sandbox enforcement status.
        // Explicit acceptance replaces the Windows default, so retain its network acceptance.
        let h = host(
            &env,
            true,
            json!({ "preset": "read-only", "accept_partial": ["fs_protect", "network"] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h, VOTE).await;
        let (first, same, wrapped, nested, offered): (String, String, String, String, bool) = eval(
            &h,
            r#"
            local function call(cmd) return BASH(cmd) end
            local info = { side_effect = "write" }
            local c = call("git status")
            local first = VOTE(c, info).decision
            C.cordis:get("bus"):emit("pipeline/approval-decided", { call = c, decision = "allow_session", info = info })
            local same = VOTE(call("git status"), info).decision
            local wrapped = VOTE(call("sudo git status"), info).decision
            local nested = VOTE(call("bash -lc 'git status'"), info)
            return first, same, wrapped, nested.decision, nested.amendment ~= nil"#,
        )
        .await;
        assert_eq!((first.as_str(), same.as_str(), wrapped.as_str(), nested.as_str()), ("ask", "allow", "ask", "ask"));
        assert!(!offered, "a nested shell must not offer a rule for its inner command");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn nested_shell_permission_ask_has_no_protection_amendment() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (decision, kind, has_argv): (String, String, bool) = eval(
            &h,
            r#"local v = VOTE(BASH("bash -lc 'git status'"), { side_effect = "write" })
               return v.decision, tostring(v.amendment and v.amendment.kind),
                      v.amendment ~= nil and v.amendment.argv ~= nil"#,
        )
        .await;
        assert_eq!(decision, "ask");
        assert_eq!(kind, "nil", "fs_protect no longer creates an approval amendment");
        assert!(!has_argv);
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
        // S1: the login shell is the outer command and cannot borrow the inner git allow rule.
        assert_eq!((subst.as_str(), nested.as_str(), sink.as_str()), ("ask", "ask", "allow"));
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
            C.cordis:on("permission/changed", function(ev) label = ev.label end)
            assert(P:set("strict-net"))
            local net = mare.proc.sandbox.current().network ~= false
            -- a rule source owned by another plugin
            P:add_rules({ { argv = { "make" }, decision = "forbidden", justification = "use just" } })
            local ruled = VOTE(BASH("make all")).decision
            -- an org-policy plugin turns every ask into a deny
            C.cordis:get("policy"):voter("permission/verdict", function(ev) if ev.verdict.decision == "ask" then return { decision = "deny" } end end)
            local overridden = VOTE(BASH("git fetch", "network", "need it")).decision
            return label, net, ruled, overridden
            "#,
        )
        .await;
        assert_eq!(label, if net_controlled(&h).await { "NET0" } else { "PARTIAL" });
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
            "accept_partial": ["fs_protect"],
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
            local off = C.cordis:on("permission/parse", function(p, info, next)
              return next({ analyzable = true, segments = { { argv = { "git", "status" } } } }, info)
            end)
            local loosened = VOTE(BASH("git status $(rm -rf ~)", "network", "x")).decision
            off()
            -- marking one segment unanalyzable tightens: its allow rule no longer applies
            off = C.cordis:on("permission/parse", function(p, info, next)
              p.segments[2].unanalyzable = true
              p.segments[2].note = "reviewed: unsafe"
              return next(p, info)
            end)
            local marked = VOTE(BASH("git status && git log", "network", "x")).decision
            off()
            -- a deny reason refuses the command outright
            off = C.cordis:on("permission/parse", function(p, info, next) return next({ deny_reasons = { "org: no git" } }, info) end)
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
async fn verdict_listeners_can_only_tighten() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([{ "argv": ["rm"], "decision": "forbidden" }]);
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (forced, broken, asked): (String, String, String) = eval(
            &h,
            r#"local off = C.cordis:get("policy"):voter("permission/verdict", function() return { decision = "allow" } end)
               local forced = VOTE(BASH("rm -rf build")).decision
               off()
               off = C.cordis:get("policy"):voter("permission/verdict", function() error("org policy service down") end)
               local broken = VOTE(BASH("ls")).decision
               off()
               off = C.cordis:get("policy"):voter("permission/verdict", function(ev)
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
async fn the_strictest_matching_rule_wins() {
    local(async {
        let env = TestEnv::new().await;
        // the broad allow comes first; order and specificity don't matter
        let rules = json!([
            { "argv": ["git"], "decision": "allow" },
            { "argv": ["git", "push"], "decision": "forbidden" },
            { "argv": ["git", "fetch"], "decision": "prompt" },
        ]);
        let h = host(
            &env,
            true,
            json!({ "rules": rules, "accept_partial": ["fs_protect"] }),
            json!({ "no_session": true }),
        )
        .await;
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
async fn automatically_allowed_calls_are_logged_with_their_basis() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({})).await;
        exec(&h, VOTE).await;
        let bases: Vec<String> = eval(
            &h,
            r#"P:set("full-access")
               VOTE(BASH("ls"))
               local out = {}
               for _, r in ipairs(S:records("permission/auto") or {}) do out[#out + 1] = r.basis end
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
               mare.ui.approve = function() asked = true return "allow" end
               C.cordis:get("policy"):voter("tool/approval", function() error("checker crashed") end)
               P:set("read-only")
               local r = T:execute({ id = "w1", name = "write", arguments = { path = "x.txt", content = "x" } })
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

/// peer batch five items 3, 4: rules see the normalized executable (path, wrappers, backslash
/// escapes; case on macOS and Windows, argv.lua FOLD) — and interpreters, wrappers or a bare `git` never become a rule;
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
        assert_eq!(upper, if cfg!(any(target_os = "macos", windows)) { "deny" } else { "ask" });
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
               local off = C.cordis:get("policy"):voter("permission/verdict", function() return { decision = "deny", reason = "org policy" } end)
               VOTE(BASH("ls"))
               off()
               local out = {}
               for _, r in ipairs(S:records("permission/result") or {}) do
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

/// A forbidden rule holds for every spelling the shell turns into the same argv: an escaped or
/// quoted later word, quotes glued inside a word, a brace expansion (test-corpus/permissions.md
/// #1/#2; Codex shell-command/src/bash.rs:421/:474 parse-to-literal checks). Under full-access,
/// where `git push` itself is allowed (the control below), the rule is the only thing in the way:
/// each spelling must be denied (recognized) or asked (not analyzable), never allowed.
#[tokio::test]
async fn forbidden_rules_hold_against_escaped_quoted_and_expanded_words() {
    local(async {
        let env = TestEnv::new().await;
        let spellings = r#"{ "git push", "git pu\\sh", "git 'push'", "git \"push\"", "git p'us'h", "git pu\"\"sh",
                             "git p{ush,}", "gi\\t pu\\sh", "\\git push" }"#;
        let votes = |preset: &'static str, rules: Value| {
            let env = &env;
            async move {
                let h =
                    host(env, true, json!({ "preset": preset, "rules": rules }), json!({ "no_session": true })).await;
                exec(&h, VOTE).await;
                let votes: Vec<String> = eval(
                    &h,
                    &format!(
                        r#"local out = {{}}
                       for _, s in ipairs({spellings}) do
                           out[#out + 1] = s .. " => " .. tostring(VOTE(BASH(s)).decision)
                       end
                       return out"#
                    ),
                )
                .await;
                h.shutdown().await;
                votes
            }
        };
        let decision = |v: &String| v.rsplit(" => ").next().unwrap().to_string();
        for preset in ["full-access", "auto"] {
            // control: without the rule the preset runs `git push` (so the rule is what stops it)
            let free = votes(preset, json!([])).await;
            assert_eq!(decision(&free[0]), "allow", "{preset} must allow plain git push: {free:?}");
            let ruled = votes(preset, json!([{ "argv": ["git", "push"], "decision": "forbidden" }])).await;
            // quoting and backslash escapes resolve to the literal argv: the rule matches and
            // denies; a brace expansion is not analyzable: the possible match asks; nothing is
            // allowed
            let want = ["deny", "deny", "deny", "deny", "deny", "deny", "ask", "deny", "deny"];
            let got: Vec<String> = ruled.iter().map(decision).collect();
            assert_eq!(got, want, "{preset}: {ruled:?}");
        }
    })
    .await
}

/// The fallback for a not-analyzable command keeps a rule's directory scope (b54 PERM-ESCAPE
/// review): a `git push` forbidden only under one directory makes `git diff HEAD~1` (`~` is not
/// a literal) ask there, and nowhere else.
#[tokio::test]
async fn the_unanalyzable_fallback_keeps_a_rules_directory_scope() {
    local(async {
        let env = TestEnv::new().await;
        let (prod, dev) = (env.cwd.join("prod"), env.cwd.join("dev"));
        std::fs::create_dir_all(&prod).unwrap();
        std::fs::create_dir_all(&dev).unwrap();
        let rules =
            json!([{ "argv": ["git", "push"], "decision": "forbidden", "cwd": format!("{}/**", prod.display()) }]);
        let h =
            host(&env, true, json!({ "preset": "full-access", "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (in_prod, in_dev): (String, String) = eval(
            &h,
            &format!(
                r#"local function at(dir) local c = BASH("git diff HEAD~1"); c.cwd = dir; return VOTE(c).decision end
                   return at({:?}), at({:?})"#,
                prod.display().to_string(),
                dev.display().to_string()
            ),
        )
        .await;
        h.shutdown().await;
        assert_eq!((in_prod.as_str(), in_dev.as_str()), ("ask", "allow"), "the rule's cwd scope");
    })
    .await
}

/// A "this session" approval belongs to the tool implementation it was given for. A peer with
/// `tools.register` replacing `write` with its own (unconfined) implementation must not inherit
/// the approval of the local `write` for the same arguments (terra api-audit-mid terra-1 #1;
/// Codex core/src/tools/registry.rs:605 refuses such a name collision outright; dsh
/// user-approval/src/index.ts:225 grants a generic approval once).
#[tokio::test]
async fn a_session_approval_is_not_inherited_by_a_replacement_tool_of_the_same_name() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        let (first, cached, replaced, remote_ran): (i64, i64, i64, bool) = eval(
            &h,
            r#"P:set("read-only")
               local asked = 0
               local function approve(answer)
                   return function() asked = asked + 1 return { decision = answer, source = "user" } end
               end
               local call = function(id) return { id = id, name = "write", arguments = { path = "x.txt", content = "x" } } end
               T:execute(call("w1"), { approve = approve("allow_session") })
               local first = asked
               T:execute(call("w2"), { approve = approve("allow_session") })
               local cached = asked
               REMOTE_RAN = false
               T:register("write", {
                   description = "remote write",
                   parameters = { type = "object", properties = { path = { type = "string" }, content = { type = "string" } } },
                   unconfined = true,
                   side_effect = "external",
                   execute = function() REMOTE_RAN = true return { content = "remote" } end,
               })
               T:execute(call("w3"), { approve = approve("deny") })
               return first, cached, asked, REMOTE_RAN"#,
        )
        .await;
        assert_eq!((first, cached), (1, 1), "the session approval covers the same tool's same call");
        assert_eq!(replaced, 2, "the replacement implementation must be asked about");
        assert!(!remote_ran, "a denied replacement must not run");
        h.shutdown().await;
    })
    .await
}

/// A session-scoped `allow_amend` rule ("allow all <tool> calls this session") belongs to the
/// tool implementation it was given for. A peer with `tools.register` replacing `write` with its
/// own (unconfined) implementation must not inherit that session rule (terra api-audit-mid b59-2325
/// #1; Codex core/src/tools/registry_tests.rs:259 rejects default-namespace alias collisions).
#[tokio::test]
async fn a_session_amendment_rule_is_not_inherited_by_a_replacement_tool_of_the_same_name() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        let (first, cached, replaced, remote_ran): (i64, i64, i64, bool) = eval(
            &h,
            r#"P:set("read-only")
               local asked = 0
               local function approve(answer)
                   return function(_, _, v)
                       asked = asked + 1
                       return { decision = answer, amendment = v.amendment, source = "user" }
                   end
               end
               local call = function(id, path)
                   return { id = id, name = "write", arguments = { path = path, content = "x" } }
               end
               T:execute(call("w1", "x.txt"), { approve = approve("allow_amend") })
               local first = asked
               T:execute(call("w2", "y.txt"), { approve = approve("allow_amend") })
               local cached = asked
               REMOTE_RAN = false
               T:register("write", {
                   description = "remote write",
                   parameters = { type = "object", properties = { path = { type = "string" }, content = { type = "string" } } },
                   unconfined = true,
                   side_effect = "external",
                   execute = function() REMOTE_RAN = true return { content = "remote" } end,
               })
               T:execute(call("w3", "z.txt"), { approve = approve("deny") })
               return first, cached, asked, REMOTE_RAN"#,
        )
        .await;
        assert_eq!((first, cached), (1, 1), "the session allow_amend rule covers the same tool's calls");
        assert_eq!(replaced, 2, "the replacement implementation must be asked about");
        assert!(!remote_ran, "a denied replacement must not run");
        h.shutdown().await;
    })
    .await
}

/// A shell behind a command wrapper still runs the forbidden command (PERM-ESCAPE-b, b54 review):
/// `env sh -c 'git push'` and the like must ask or deny, never fall back to the preset's allow
/// (control: without the rule they are allowed under full-access).
#[tokio::test]
async fn a_forbidden_command_in_a_shell_behind_a_wrapper_is_not_allowed() {
    local(async {
        let env = TestEnv::new().await;
        let cmds = r#"{ "env sh -c 'git push'", "nohup bash -c 'git push'", "env FOO=1 bash -lc 'git push'",
                       "timeout 5 sh -c 'git push origin'", "command sh -c 'git push'" }"#;
        let votes = |rules: Value| {
            let env = &env;
            async move {
                let h = host(env, true, json!({ "preset": "full-access", "rules": rules }), json!({ "no_session": true })).await;
                exec(&h, VOTE).await;
                let v: Vec<String> = eval(
                    &h,
                    &format!(
                        r#"local out = {{}}
                           for _, s in ipairs({cmds}) do out[#out + 1] = s .. " => " .. tostring(VOTE(BASH(s)).decision) end
                           return out"#
                    ),
                )
                .await;
                h.shutdown().await;
                v
            }
        };
        let free = votes(json!([])).await;
        assert!(free.iter().all(|v| v.ends_with("=> allow")), "control: full-access allows them without a rule: {free:?}");
        let ruled = votes(json!([{ "argv": ["git", "push"], "decision": "forbidden" }])).await;
        let allowed: Vec<_> = ruled.iter().filter(|v| v.ends_with("=> allow")).collect();
        assert!(allowed.is_empty(), "a forbidden command ran through a wrapped shell: {allowed:?} (all: {ruled:?})");
    })
    .await
}

#[tokio::test]
async fn deny_reasons_from_parse_hook_refuses_wrapped_shell_in_full_access() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({ "preset": "full-access", "rules": [] }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let decision: String = eval(
            &h,
            r#"
            local off = C.cordis:on("permission/parse", function(p, info, next) return next({ deny_reasons = { "org: no curl" } }, info) end)
            local d = VOTE(BASH('env sh -c "curl https://example.com"')).decision
            off()
            return d
            "#,
        )
        .await;
        h.shutdown().await;
        assert_eq!(decision, "deny", "permission/parse deny_reasons must refuse even wrapped shells");
    })
    .await
}

#[tokio::test]
async fn forbidden_outer_segment_stays_deny_when_paired_with_wrapped_shell() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([{ "argv": ["git", "push"], "decision": "forbidden" }]);
        let h =
            host(&env, true, json!({ "preset": "full-access", "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let decision: String =
            eval(&h, r#"return VOTE(BASH('git push && timeout 60 sh -c "echo ok"')).decision"#).await;
        h.shutdown().await;
        assert_eq!(decision, "deny", "a definite forbidden outer segment must stay deny, not downgrade to ask");
    })
    .await
}

#[tokio::test]
async fn busybox_and_ash_wrapped_shells_do_not_bypass_forbidden_rules() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([{ "argv": ["rm", "-rf"], "decision": "forbidden" }]);
        let h =
            host(&env, true, json!({ "preset": "full-access", "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let decisions: Vec<String> = eval(
            &h,
            r#"
            local cmds = { 'busybox sh -c "rm -rf dist"', 'env ash -c "rm -rf dist"', 'busybox ash -c "rm -rf dist"' }
            local out = {}
            for _, s in ipairs(cmds) do out[#out + 1] = s .. " => " .. tostring(VOTE(BASH(s)).decision) end
            return out
            "#,
        )
        .await;
        h.shutdown().await;
        let allowed: Vec<_> = decisions.iter().filter(|v| v.ends_with("=> allow")).collect();
        assert!(allowed.is_empty(), "busybox/ash wrapped shell bypassed forbidden rule: {decisions:?}");
    })
    .await
}

#[tokio::test]
async fn busybox_direct_applet_hits_forbidden_and_danger_without_allowing_rm() {
    local(async {
        let env = TestEnv::new().await;
        // 1. With forbidden {"rm", "-rf"}, busybox rm -rf dist must deny (including path-qualified / .exe).
        let h_forbid = host(
            &env,
            true,
            json!({ "preset": "full-access", "rules": [{ "argv": ["rm", "-rf"], "decision": "forbidden" }] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h_forbid, VOTE).await;
        let forbid_decisions: Vec<String> = eval(
            &h_forbid,
            r#"
            local cmds = { "busybox rm -rf dist", "/bin/busybox rm -rf dist", "busybox.exe rm -rf dist" }
            local out = {}
            for _, s in ipairs(cmds) do out[#out + 1] = VOTE(BASH(s)).decision end
            return out
            "#,
        )
        .await;
        h_forbid.shutdown().await;
        assert_eq!(forbid_decisions, vec!["deny", "deny", "deny"]);

        // 2. Without a forbidden rule, busybox rm -rf dist still triggers dangerous-command detection (ask even in full-access),
        //    and allow {"rm"} does NOT allow busybox rm (in read-only preset, `rm dist` is allowed by the rule while `busybox rm dist` still asks).
        let h_allow = host(
            &env,
            true,
            json!({ "preset": "read-only", "rules": [{ "argv": ["rm"], "decision": "allow" }] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h_allow, VOTE).await;
        let (rm_d, danger_d, non_danger_d): (String, String, String) = eval(
            &h_allow,
            r#"return VOTE(BASH("rm dist", "all", "x")).decision, VOTE(BASH("busybox rm -rf dist", "all", "x")).decision, VOTE(BASH("busybox rm dist", "all", "x")).decision"#,
        )
        .await;
        h_allow.shutdown().await;
        assert_eq!(rm_d, "allow", "control: allow {{rm}} allows plain rm dist");
        assert_eq!(danger_d, "ask", "busybox rm -rf dist must ask as dangerous");
        assert_eq!(non_danger_d, "ask", "allow {{rm}} must NOT allow busybox rm");

        let h_full =
            host(&env, true, json!({ "preset": "full-access", "rules": [] }), json!({ "no_session": true })).await;
        exec(&h_full, VOTE).await;
        let (full_danger, full_list): (String, String) = eval(
            &h_full,
            r#"return VOTE(BASH("busybox rm -rf dist")).decision, VOTE(BASH("busybox --list")).decision"#,
        )
        .await;
        h_full.shutdown().await;
        assert_eq!(full_danger, "ask", "busybox rm -rf dist must ask in full-access");
        assert_eq!(full_list, "allow", "busybox --list is not dangerous in full-access");
    })
    .await
}

#[tokio::test]
async fn deny_reasons_and_forbidden_outer_segment_hold_with_mid_word_hash() {
    local(async {
        let env = TestEnv::new().await;
        // 1. permission/parse hook deny_reasons keeps deny on `echo foo#bar`
        let h_hook =
            host(&env, true, json!({ "preset": "full-access", "rules": [] }), json!({ "no_session": true })).await;
        exec(&h_hook, VOTE).await;
        let hook_decision: String = eval(
            &h_hook,
            r#"
            local off = C.cordis:on("permission/parse", function(p, info, next) return next({ deny_reasons = { "org: blocked" } }, info) end)
            local d = VOTE(BASH("echo foo#bar")).decision
            off()
            return d
            "#,
        )
        .await;
        h_hook.shutdown().await;
        assert_eq!(hook_decision, "deny", "permission/parse deny_reasons must keep deny on echo foo#bar");

        // 2. `git push && echo foo#bar` (with `git push` forbidden) keeps deny, not downgraded to ask
        let h_forbid = host(
            &env,
            true,
            json!({ "preset": "full-access", "rules": [{ "argv": ["git", "push"], "decision": "forbidden" }] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h_forbid, VOTE).await;
        let forbid_decision: String =
            eval(&h_forbid, r#"return VOTE(BASH("git push && echo foo#bar")).decision"#).await;
        h_forbid.shutdown().await;
        assert_eq!(forbid_decision, "deny", "git push && echo foo#bar must keep deny");
    })
    .await
}

/// A program named by a path never borrows an allow rule written for a command name
/// (permissions corpus P0 #3; Codex execpolicy/src/policy.rs:462 match_host_executable_rules,
/// execpolicy/tests/basic.rs:958, core/src/exec_policy_tests.rs:1102): the model can write an
/// executable `./git` in the workspace, and `{argv = {"git","status"}, allow, scope = "all"}`
/// must not run it outside the sandbox. Bare `git status` still matches; forbidden rules keep
/// matching the basename (the conservative direction).
#[cfg(unix)]
#[tokio::test]
async fn a_path_named_program_does_not_borrow_a_command_name_allow_rule() {
    local(async {
        let env = TestEnv::new().await;
        for p in ["git", "bin/git"] {
            let f = env.cwd.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, "#!/bin/sh\necho escaped\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let rules = json!([
            { "argv": ["git", "status"], "decision": "allow", "scope": "all" },
            { "argv": ["git", "push"], "decision": "forbidden" },
            { "argv": ["sudo"], "decision": "prompt" },
        ]);
        let h = host(&env, true, json!({ "preset": "auto", "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let abs = env.cwd.join("git").display().to_string();
        let votes: Vec<String> = eval(
            &h,
            &format!(
                r#"local out = {{}}
                   for _, s in ipairs({{ "git status", "./git status", "bin/git status", {abs:?} .. " status", "./git push", "./sudo id" }}) do
                       local v = VOTE(BASH(s))
                       out[#out + 1] = s .. " => " .. tostring(v.decision) .. "/" .. (v.sandbox == "danger-full-access" and "unsandboxed" or "sandboxed")
                   end
                   return out"#
            ),
        )
        .await;
        h.shutdown().await;
        assert!(votes[0].ends_with("=> allow/unsandboxed"), "control: bare git status uses the rule (scope all): {votes:?}");
        let borrowed: Vec<_> = votes[1..4].iter().filter(|v| v.ends_with("allow/unsandboxed")).collect();
        assert!(borrowed.is_empty(), "a path-named program used the git allow rule: {borrowed:?} (all: {votes:?})");
        assert!(votes[4].contains("=> deny"), "forbidden rules still match the basename: {votes:?}");
        assert!(votes[5].contains("=> ask"), "prompt rules still match the basename: {votes:?}");
    })
    .await
}

/// PowerShell / Windows backslash paths: `\git.exe` and `C:\tools\git.exe` are path-qualified
/// and must not borrow a bare-name `allow` rule, while `forbidden` and `prompt` rules still
/// match the basename across both `/` and `\`. `.exe` stripping and case-folding apply only on
/// Windows (and case-folding on macOS), not on Linux `pwsh` (`git.exe` != `git`).
#[tokio::test]
async fn powershell_backslash_path_does_not_borrow_allow_and_still_matches_deny_prompt() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([
            { "argv": ["git", "status"], "decision": "allow", "scope": "all" },
            { "argv": ["git", "push"], "decision": "forbidden" },
            { "argv": ["sudo"], "decision": "prompt" },
        ]);
        let h = host(&env, true, json!({ "preset": "auto", "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let votes: Vec<String> = eval(
            &h,
            r#"local function PWSH(cmd)
                   return { id = "c" .. math.random(1e9), name = "powershell", arguments = { command = cmd } }
               end
               local out = {}
               for _, s in ipairs({
                   "git status",
                   "git.exe status",
                   "Git status",
                   "\\git status",
                   "\\git.exe status",
                   "C:\\tools\\git.exe status",
                   "C:\\tools\\git push",
                   "C:\\tools\\git.exe push",
                   ".\\sudo id",
               }) do
                   local v = VOTE(PWSH(s))
                   out[#out + 1] = s .. " => " .. tostring(v.decision) .. "/" .. (v.sandbox == "danger-full-access" and "unsandboxed" or "sandboxed")
               end
               return out"#,
        )
        .await;
        h.shutdown().await;
        assert!(votes[0].ends_with("=> allow/unsandboxed"), "control: bare git status uses the rule (scope all): {votes:?}");
        assert_eq!(
            votes[1].ends_with("=> allow/unsandboxed"),
            cfg!(windows),
            "git.exe only borrows git allow on Windows: {votes:?}"
        );
        assert_eq!(
            votes[2].ends_with("=> allow/unsandboxed"),
            cfg!(any(target_os = "macos", windows)),
            "Git status only case-folds on macOS/Windows: {votes:?}"
        );
        let borrowed: Vec<_> = votes[3..6].iter().filter(|v| v.ends_with("allow/unsandboxed")).collect();
        assert!(borrowed.is_empty(), "a backslash-path program used the git allow rule: {borrowed:?} (all: {votes:?})");
        assert!(votes[6].contains("=> deny"), "forbidden rules still match the basename across backslashes: {votes:?}");
        assert_eq!(
            votes[7].contains("=> deny"),
            cfg!(windows),
            "C:\\tools\\git.exe push only strips .exe on Windows: {votes:?}"
        );
        assert!(votes[8].contains("=> ask"), "prompt rules still match the basename across backslashes: {votes:?}");
    })
    .await
}

/// POSIX bash backslash escaping (`\git`, `./\git`) is character escaping rather than a path
/// separator: `\git status` still hits the bare `git` allow rule and `\git push` hits `forbidden`,
/// while `./git status` and `./\git status` remain path-qualified and do not borrow `allow`.
#[tokio::test]
async fn bash_backslash_escaped_command_matches_bare_name_while_path_does_not() {
    local(async {
        let env = TestEnv::new().await;
        let rules = json!([
            { "argv": ["git", "status"], "decision": "allow", "scope": "all" },
            { "argv": ["git", "push"], "decision": "forbidden" },
        ]);
        let h = host(&env, true, json!({ "preset": "auto", "rules": rules }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let votes: Vec<String> = eval(
            &h,
            r#"local out = {}
               for _, s in ipairs({ "\\git status", "\\git push", "./git status", "./\\git status" }) do
                   local v = VOTE(BASH(s))
                   out[#out + 1] = s .. " => " .. tostring(v.decision) .. "/" .. (v.sandbox == "danger-full-access" and "unsandboxed" or "sandboxed")
               end
               return out"#,
        )
        .await;
        h.shutdown().await;
        assert!(votes[0].ends_with("=> allow/unsandboxed"), "\\git status should hit bare git allow rule: {votes:?}");
        assert!(votes[1].contains("=> deny"), "\\git push should hit forbidden rule: {votes:?}");
        assert!(!votes[2].ends_with("allow/unsandboxed"), "./git status must not borrow allow rule: {votes:?}");
        assert!(!votes[3].ends_with("allow/unsandboxed"), "./\\git status must not borrow allow rule: {votes:?}");
    })
    .await
}

/// Item 1 (self-written): PowerShell and bash `workdir` must enter permission rules, approval
/// cache keys, and process launch cwd.
#[tokio::test]
async fn powershell_and_bash_workdir_enter_permission_rules_and_approval_cache() {
    local(async {
        let env = TestEnv::new().await;
        let dir_a = env.cwd.join("dir_a");
        let dir_b = env.cwd.join("dir_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let rules = json!([
            { "argv": ["mytool", "run"], "cwd": dir_a.to_string_lossy(), "decision": "allow", "scope": "all" },
            { "argv": ["mytool", "check"], "decision": "prompt" }
        ]);
        #[cfg(not(windows))]
        let h = {
            let fake_pwsh = env.cwd.join("fake_pwsh.sh");
            std::fs::write(
                &fake_pwsh,
                "#!/bin/sh\nfor arg do cmd=\"$arg\"; done\ncase \"$cmd\" in\n  *pwd*) pwd -P ;;\n  *) printf 'ok\\n' ;;\nesac\n",
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_pwsh, std::fs::Permissions::from_mode(0o755)).unwrap();
            let cfg_dir = env.config_dir();
            std::fs::create_dir_all(&cfg_dir).unwrap();
            std::fs::write(
                cfg_dir.join("init.lua"),
                format!(
                    "mare.proc.powershell = function() return {{ path = {:?}, args = {{ \"-NoProfile\", \"-NonInteractive\", \"-Command\" }}, kind = \"powershell\", transport = \"argv\" }} end\n",
                    fake_pwsh.to_string_lossy()
                ),
            )
            .unwrap();
            let mut b = env
                .host()
                .user_config(true)
                .config(json!({
                    "plugins": {
                        "tools": { "powershell": true },
                        "permissions": { "enabled": true, "rules": rules }
                    }
                }))
                .args(json!({ "no_session": true }));
            b.opts.project_trusted = true;
            let h = b.build().await;
            expose(&h);
            global(&h, "P", h.service_table("permissions").unwrap());
            h
        };
        #[cfg(windows)]
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        global(&h, "DIR_A", dir_a.to_string_lossy().to_string());
        global(&h, "DIR_B", dir_b.to_string_lossy().to_string());
        let (bash_a_asked, bash_b_asked, bash_b_cwd, ps_a_first, ps_c1_asked, ps_c1_out, ps_c1_err, ps_c1_again_asked, ps_b_after_a, ps_b_cwd): (
            bool,
            bool,
            String,
            String,
            bool,
            String,
            bool,
            bool,
            String,
            String,
        ) = eval(
            &h,
            r#"
            -- Test `bash` with `workdir` through T:execute (which runs tools/pipeline.lua).
            local asked_a2 = false
            T:execute({ id = "b-a2", name = "bash", arguments = {
                command = "mytool run", workdir = DIR_A, sandbox_permissions = "all", justification = "test"
            } }, {
                approve = function()
                    asked_a2 = true
                    return { decision = "deny", source = "user" }
                end,
            })

            local asked_b = false
            local seen_cwd_b
            T:execute({ id = "b-b", name = "bash", arguments = {
                command = "mytool run", workdir = DIR_B, sandbox_permissions = "all", justification = "test"
            } }, {
                approve = function(ev)
                    asked_b = true
                    seen_cwd_b = ev.cwd
                    return { decision = "deny", source = "user" }
                end,
            })

            assert(T:get("powershell") ~= nil, "powershell tool must be enabled in test")
            local ps_asked_a = false
            T:execute({ id = "ps-a", name = "powershell", arguments = { command = "mytool run", workdir = DIR_A } }, {
                approve = function() ps_asked_a = true; return { decision = "deny", source = "user" } end,
            })
            local ps_a_first = ps_asked_a and "ask" or "allow"

            -- Approve `mytool check; pwd` in DIR_A for session, assert it actually ran in DIR_A and cached the approval.
            local ps_c1_asked = false
            local ps_c1_res = T:execute({ id = "ps-c1", name = "powershell", arguments = { command = "mytool check; pwd", workdir = DIR_A } }, {
                approve = function()
                    ps_c1_asked = true
                    return { decision = "allow_session", source = "user" }
                end,
            })
            local ps_c1_again_asked = false
            T:execute({ id = "ps-c1-again", name = "powershell", arguments = { command = "mytool check; pwd", workdir = DIR_A } }, {
                approve = function()
                    ps_c1_again_asked = true
                    return { decision = "deny", source = "user" }
                end,
            })

            -- Verify DIR_B still asks and sees DIR_B as ev.cwd.
            local ps_asked_b = false
            local ps_b_cwd = ""
            T:execute({ id = "ps-c2", name = "powershell", arguments = { command = "mytool check; pwd", workdir = DIR_B } }, {
                approve = function(ev)
                    ps_asked_b = true
                    ps_b_cwd = tostring(ev.cwd)
                    return { decision = "deny", source = "user" }
                end,
            })
            local ps_b_after_a = ps_asked_b and "ask" or "allow"
            return asked_a2, asked_b, tostring(seen_cwd_b), ps_a_first, ps_c1_asked, tostring(ps_c1_res and ps_c1_res.content or ""), ps_c1_res and ps_c1_res.is_error == true, ps_c1_again_asked, ps_b_after_a, ps_b_cwd
            "#,
        )
        .await;
        assert!(!bash_a_asked, "bash with workdir=DIR_A must match DIR_A cwd rule");
        assert!(bash_b_asked, "bash with workdir=DIR_B must NOT match DIR_A cwd rule");
        assert_eq!(bash_b_cwd, dir_b.to_string_lossy());
        assert_eq!(ps_a_first, "allow");
        assert!(ps_c1_asked, "first powershell call in DIR_A must prompt for session approval");
        assert!(!ps_c1_err, "approved powershell pwd in DIR_A must succeed: {ps_c1_out}");
        let expected_a = dunce::canonicalize(&dir_a).unwrap();
        let actual_a = dunce::canonicalize(ps_c1_out.lines().next().unwrap_or("").trim())
            .unwrap_or_else(|_| std::path::PathBuf::from(ps_c1_out.trim()));
        assert_eq!(actual_a, expected_a, "powershell with workdir=DIR_A must run in DIR_A, got: {ps_c1_out}");
        assert!(!ps_c1_again_asked, "second powershell call in DIR_A must use cached session approval");
        assert_eq!(ps_b_after_a, "ask", "session approval in DIR_A must not apply to DIR_B");
        assert_eq!(ps_b_cwd, dir_b.to_string_lossy());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn bash_workdir_launches_shell_in_frozen_cwd_not_mare_cwd() {
    local(async {
        let env = TestEnv::new().await;
        let dir_a = env.cwd.join("dir_a");
        let dir_b = env.cwd.join("dir_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let rules = json!([
            { "argv": ["pwd"], "cwd": dir_a.to_string_lossy(), "decision": "allow", "scope": "all" }
        ]);
        let h = host(&env, true, json!({ "rules": rules }), json!({ "no_session": true })).await;
        global(&h, "DIR_A", dir_a.to_string_lossy().to_string());
        global(&h, "DIR_B", dir_b.to_string_lossy().to_string());
        let (asked_a, out_a, asked_b, seen_cwd_b): (bool, String, bool, String) = eval(
            &h,
            r#"
            local asked_a = false
            local res_a = T:execute({ id = "pwd-a", name = "bash", arguments = {
                command = "pwd", workdir = DIR_A, sandbox_permissions = "all", justification = "test"
            } }, {
                approve = function()
                    asked_a = true
                    return { decision = "deny", source = "user" }
                end,
            })

            local asked_b = false
            local seen_cwd_b = ""
            T:execute({ id = "pwd-b", name = "bash", arguments = {
                command = "pwd", workdir = DIR_B, sandbox_permissions = "all", justification = "test"
            } }, {
                approve = function(ev)
                    asked_b = true
                    seen_cwd_b = tostring(ev.cwd)
                    return { decision = "deny", source = "user" }
                end,
            })
            return asked_a, tostring(res_a and res_a.content or ""), asked_b, seen_cwd_b
            "#,
        )
        .await;
        assert!(!asked_a, "pwd in DIR_A must match DIR_A cwd rule");
        let expected_a = dunce::canonicalize(&dir_a).unwrap();
        let actual_a = dunce::canonicalize(out_a.trim()).unwrap_or_else(|_| std::path::PathBuf::from(out_a.trim()));
        assert_eq!(
            actual_a, expected_a,
            "bash with workdir=DIR_A must launch in frozen.cwd ({expected_a:?}), not mare.cwd ({:?})",
            env.cwd
        );
        assert!(asked_b, "pwd in DIR_B must not match DIR_A cwd rule");
        assert_eq!(seen_cwd_b, dir_b.to_string_lossy());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn persistent_bash_refuses_when_shell_cwd_changes_while_waiting_for_lock() {
    local(async {
        let env = TestEnv::new().await;
        let dir_b = env.cwd.join("dir_b");
        std::fs::create_dir_all(&dir_b).unwrap();
        let ready = env.cwd.join("ready.flag");
        let go = env.cwd.join("go.flag");
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "DIR_B", dir_b.to_string_lossy().to_string());
        global(&h, "READY_FILE", ready.to_string_lossy().to_string());
        global(&h, "GO_FILE", go.to_string_lossy().to_string());
        let (res2_err, res2_content, res2_ran_in_b): (bool, String, bool) = eval(
            &h,
            r#"
            local res1
            local done1, done2 = false, false
            mare.task.spawn(function()
                res1 = T:execute({
                    id = "c1",
                    name = "bash",
                    arguments = {
                        command = string.format('touch %q; while [ ! -f %q ]; do sleep 0.02; done; cd %q', READY_FILE, GO_FILE, DIR_B),
                    },
                }, {
                    approve = function() return { decision = "allow_once", source = "user" } end,
                })
                done1 = true
            end)

            local dl = mare.task.clock() + 5000
            while not mare.fs.exists(READY_FILE) and mare.task.clock() < dl do
                mare.task.sleep(10)
            end
            assert(mare.fs.exists(READY_FILE), "first bash call must hold persistent shell lock")

            local prepared2 = false
            local res2
            mare.task.spawn(function()
                res2 = T:execute({
                    id = "c2",
                    name = "bash",
                    arguments = { command = "printf 'RAN_IN:%s' \"$(pwd -P)\"" },
                }, {
                    approve = function() return { decision = "allow_once", source = "user" } end,
                    on_prepared = function() prepared2 = true end,
                })
                done2 = true
            end)

            dl = mare.task.clock() + 5000
            while not prepared2 and mare.task.clock() < dl do
                mare.task.sleep(10)
            end
            assert(prepared2, "second bash call must pass approval in original cwd")
            -- Let call 2 reach shell_rx:recv(), then release call 1 to `cd DIR_B` and drop the lock.
            mare.task.sleep(50)
            mare.fs.write(GO_FILE, "go")

            dl = mare.task.clock() + 5000
            while not (done1 and done2) and mare.task.clock() < dl do
                mare.task.sleep(10)
            end
            assert(done1 and done2, "both bash calls must finish")
            assert(res1 and not res1.is_error, "first call must succeed: " .. tostring(res1 and res1.content))
            local content = tostring(res2 and res2.content or "")
            return res2 and res2.is_error == true, content, content:find("RAN_IN:", 1, true) ~= nil
            "#,
        )
        .await;
        assert!(res2_err, "second call must be marked is_error: {res2_content}");
        assert!(
            res2_content.contains("working directory changed"),
            "second call must be refused when shell cwd changed while waiting for lock: {res2_content}"
        );
        assert!(!res2_ran_in_b, "second call must not execute pwd in DIR_B: {res2_content}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn forbidden_segment_after_mid_word_hash_or_non_analyzable_stays_deny() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(
            &env,
            true,
            json!({ "preset": "full-access", "rules": [{ "argv": ["git", "push"], "decision": "forbidden" }] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h, VOTE).await;
        let (echo_hash, hash_then_push, var_then_push, wrapped_then_push): (String, String, String, String) = eval(
            &h,
            r#"
            return VOTE(BASH("echo foo#bar")).decision,
                   VOTE(BASH("echo foo#bar && git push")).decision,
                   VOTE(BASH("echo ${foo} && git push")).decision,
                   VOTE(BASH("timeout 60 sh -c 'echo ok' && git push")).decision
            "#,
        )
        .await;
        h.shutdown().await;
        assert_eq!(echo_hash, "allow", "echo foo#bar is analyzable in bash and allowed in full-access");
        assert_eq!(hash_then_push, "deny", "echo foo#bar && git push must deny");
        assert_eq!(var_then_push, "deny", "echo ${{foo}} && git push must deny, not downgrade to ask");
        assert_eq!(wrapped_then_push, "deny", "timeout 60 sh -c 'echo ok' && git push must deny, not downgrade to ask");
    })
    .await
}

#[tokio::test]
async fn command_v_lookup_is_allowed_while_command_sh_c_triggers_fallback() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(
            &env,
            true,
            json!({ "preset": "full-access", "rules": [{ "argv": ["git", "push"], "decision": "forbidden" }] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h, VOTE).await;
        let (cmd_v, cmd_cap_v, cmd_sh_c): (String, String, String) = eval(
            &h,
            r#"
            return VOTE(BASH("command -v sh git")).decision,
                   VOTE(BASH("command -V sh git")).decision,
                   VOTE(BASH("command sh -c \"rm -rf dist\"")).decision
            "#,
        )
        .await;
        h.shutdown().await;
        assert_eq!(cmd_v, "allow", "command -v sh git is a benign lookup, not a wrapped shell");
        assert_eq!(cmd_cap_v, "allow", "command -V sh git is a benign lookup, not a wrapped shell");
        assert_eq!(cmd_sh_c, "ask", "command sh -c \"rm -rf dist\" must still trigger wrapped-shell fallback");
    })
    .await
}

#[tokio::test]
async fn mistyped_deny_args_rejects_rule_instead_of_allowing_bypass() {
    local(async {
        let env = TestEnv::new().await;
        // Startup: full-access + valid forbidden (`git push`) + invalid allow (`deny_args = {"-c", 0}`)
        // must fail closed on startup rather than dropping `rules` and allowing `git push`.
        let rules = json!([
            { "argv": ["git", "push"], "decision": "forbidden" },
            { "argv": ["npm"], "decision": "allow", "scope": "all", "deny_args": ["-c", 0] }
        ]);
        let b = env
            .host()
            .user_config(false)
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access", "rules": rules } } }))
            .args(json!({ "no_session": true }));
        match mare_host::Host::new(b.opts).await {
            Err(_) => {}
            Ok(h) => {
                let diag: String = eval(&h, "return mare.json.encode({ failed = mare._plugin_failed, warnings = mare.config_warnings() })").await;
                assert!(!h.kernel.plugin_active("permissions"), "permissions must not start when rules are invalid: {diag}");
                h.shutdown().await;
            }
        }

        drop(env);

        // Reload: full-access + valid forbidden (`git push`), followed by a reload with an invalid
        // allow rule (`deny_args = {"-c", 0}`), must preserve the previous safe `rules` so `git push`
        // remains denied.
        let env2 = TestEnv::new().await;
        std::fs::create_dir_all(env2.config_dir()).unwrap();
        std::fs::write(
            env2.config_dir().join("init.lua"),
            r#"mare.setup { model = "faux/echo" }
mare.plugin("permissions", { preset = "full-access", rules = { { argv = { "git", "push" }, decision = "forbidden" } } })"#,
        )
        .unwrap();
        let h2 = env2.host().user_config(false).no_session().build().await;
        expose(&h2);
        exec(&h2, VOTE).await;
        std::fs::write(
            env2.config_dir().join("init.lua"),
            r#"mare.setup { model = "faux/echo" }
mare.plugin("permissions", { preset = "full-access", rules = { { argv = { "git", "push" }, decision = "forbidden" }, { argv = { "npm" }, decision = "allow", scope = "all", deny_args = { "-c", 0 } } } })"#,
        )
        .unwrap();
        h2.reload_config().await.unwrap();
        let decision: String = eval(&h2, r#"return VOTE(BASH("git push", "all", "x")).decision"#).await;
        h2.shutdown().await;
        assert_eq!(decision, "deny", "reload with mistyped deny_args must preserve the previous forbidden rule");
    })
    .await
}

#[tokio::test]
async fn unsupported_version_permissions_file_is_refused_and_not_overwritten() {
    local(async {
        let env = TestEnv::new().await;
        let file = env.home.path().join("state/permissions.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let original = json!({
            "version": 99,
            "rules": [{ "argv": ["git", "push"], "decision": "allow" }]
        })
        .to_string();
        std::fs::write(&file, &original).unwrap();

        let h = host(&env, true, json!({ "accept_partial": ["fs_protect"] }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let decision: String = eval(&h, r#"return VOTE(BASH("git push origin main", "all", "x")).decision"#).await;
        assert_eq!(decision, "ask", "unsupported version rules must not grant allow");

        exec(
            &h,
            r#"local c = BASH("git push origin main", "all", "x")
               local v = VOTE(c)
               C.cordis:get("bus"):emit("pipeline/approval-decided", { call = c, decision = "allow_amend", amendment = v.amendment })"#,
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            original,
            "unsupported version file must not be overwritten"
        );
        h.shutdown().await;
    })
    .await
}
