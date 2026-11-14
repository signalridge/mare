//! Shell commands: dangerous ones, network control tiers and denied writes.

use super::*;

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
async fn a_tier_without_network_control_runs_partial_unless_strict_is_configured() {
    local(async {
        let mut env = TestEnv::new().await;
        // the Windows default tier's capability set: writes (and sockets) only, no network control
        env.set_var("MARE_SANDBOX_CAPS", "fs_write,fs_protect,unix_socket");
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        if eval::<String>(&h, "return mare.proc.sandbox.capabilities().mechanism").await == "none" {
            return h.shutdown().await;
        }
        exec(&h, VOTE).await;
        let (code, enforcement, label): (i64, String, String) = eval(
            &h,
            r#"local label
               C:on("permission/changed", function(ev) label = ev.label end)
               P:set(nil, "read-only")
               local r = mare.proc.run(TRUE({ sandbox = "current" }))
               return r.code, r.sandbox.enforcement, tostring(label)"#,
        )
        .await;
        assert_eq!((code, enforcement.as_str(), label.as_str()), (0, "partial", "PARTIAL"));
        h.shutdown().await;
        // an explicit empty accept_partial is strict: refused, not silently weaker
        let h = host(&env, true, json!({ "preset": "read-only", "accept_partial": [] }), json!({ "no_session": true }))
            .await;
        exec(&h, VOTE).await;
        let (refused, label): (String, String) = eval(
            &h,
            r#"local label
               C:on("permission/changed", function(ev) label = ev.label end)
               P:set(nil, "read-only")
               local _, e = pcall(mare.proc.run, TRUE({ sandbox = "current" }))
               return tostring(e), tostring(label)"#,
        )
        .await;
        assert!(refused.contains("SANDBOX_INSUFFICIENT") && refused.contains("net_block"), "{refused}");
        assert_eq!(label, "READ");
        h.shutdown().await;
    })
    .await
}

/// Accepting the protected-path gap is visible even when network access is unrestricted.
#[tokio::test]
async fn accepted_protected_path_gap_is_badged_partial() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::create_dir(env.cwd.join(".git")).unwrap();
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(
            &env,
            true,
            json!({ "network": true, "accept_partial": ["fs_protect"] }),
            json!({ "no_session": true }),
        )
        .await;
        let (missing, label): (bool, String) = eval(
            &h,
            r#"
            local label
            C:on("permission/changed", function(ev) label = ev.label end)
            P:set(nil, "auto")
            local cur, missing = mare.proc.sandbox.current(), false
            for _, name in ipairs(cur.unavailable or {}) do if name == "fs_protect" then missing = true end end
            return missing, tostring(label)"#,
        )
        .await;
        if missing {
            assert_eq!(label, "PARTIAL");
        } else {
            assert_eq!(label, "AUTO");
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn read_only_without_network_control_asks_before_every_shell_command() {
    local(async {
        let mut env = TestEnv::new().await;
        // The default Windows tier implicitly accepts the network gap; keep this assertion
        // separate from the metadata-gap fixture needed for the auto preset below.
        env.set_var("MARE_SANDBOX_CAPS", "fs_write,fs_protect,unix_socket");
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        if eval::<String>(&h, "return mare.proc.sandbox.capabilities().mechanism").await == "none" {
            return h.shutdown().await;
        }
        let (ro, reason, implicit_network): (String, String, bool) = eval(
            &h,
            &format!(
                r#"{VOTE}
                P:set(nil, "read-only")
                local current = mare.proc.sandbox.current()
                local accepted = {{}}
                for _, cap in ipairs(current.accept_partial or {{}}) do accepted[cap] = true end
                local v = VOTE(BASH("ls"), {{ side_effect = "read" }})
                return v.decision, tostring(v.reason), accepted.net_block == true and accepted.net_proxy == true"#
            ),
        )
        .await;
        assert_eq!(ro, "ask");
        assert!(reason.contains("network is not controlled"), "{reason}");
        assert!(implicit_network, "the default tier must accept the network gap implicitly");
        h.shutdown().await;

        let h = host(
            &env,
            true,
            json!({ "preset": "auto", "accept_partial": ["fs_protect", "network"] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h, VOTE).await;
        let auto: String = eval(&h, r#"return VOTE(BASH("ls"), { side_effect = "read" }).decision"#).await;
        assert_eq!(auto, "allow", "auto permits network, and this fixture accepts the separate metadata gap");
        h.shutdown().await;
    })
    .await
}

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
async fn read_only_without_network_control_is_not_bypassed_by_rules_session_cache_or_command_tools() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_write,fs_protect,unix_socket");
        let opts = json!({
            "preset": "read-only",
            "rules": [
                { "argv": ["ls"], "decision": "allow" },
                { "tool": "cmd_probe", "decision": "allow" },
            ],
        });
        let h = host(&env, true, opts, json!({ "no_session": true })).await;
        if eval::<String>(&h, "return mare.proc.sandbox.capabilities().mechanism").await == "none" {
            return h.shutdown().await;
        }
        let (rule_dec, rule_reason, sess_dec, cmd_dec, cmd_reason): (String, String, String, String, String) = eval(
            &h,
            &format!(
                r#"{VOTE}
                P:set(nil, "read-only")
                local rule_v = VOTE(BASH("ls"), {{ side_effect = "read" }})
                local echo_call = BASH("echo hi")
                local echo_info = {{ side_effect = "read" }}
                VOTE(echo_call, echo_info)
                C:emit("tool/approval-result", {{ call = echo_call, decision = "allow_session", info = echo_info }})
                local sess_v = VOTE(BASH("echo hi"), echo_info)
                local cmd_call = {{ id = "cmd-1", name = "cmd_probe", arguments = {{}} }}
                local cmd_info = {{ side_effect = "read", command_tool = true }}
                local cmd_v = VOTE(cmd_call, cmd_info)
                return rule_v.decision, tostring(rule_v.reason), sess_v.decision, cmd_v.decision, tostring(cmd_v.reason)"#
            ),
        )
        .await;
        assert_eq!(rule_dec, "ask", "allow rule must not bypass read-only network-partial mitigation");
        assert!(rule_reason.contains("network is not controlled"), "{rule_reason}");
        assert_eq!(sess_dec, "ask", "session approval must not bypass read-only network-partial mitigation");
        assert_eq!(cmd_dec, "ask", "command tool must not bypass read-only network-partial mitigation");
        assert!(cmd_reason.contains("network is not controlled"), "{cmd_reason}");
        h.shutdown().await;
    })
    .await
}
