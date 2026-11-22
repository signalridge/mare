use super::*;

#[tokio::test]
async fn read_only_parent_caps_type_config_and_nested_child_writes() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("nested-ceiling-probe.lua"), r#"
          return {name="nested-ceiling-probe", inject={"subagent", "bus"}, apply=function(ctx)
            if mare.mode ~= "child" or mare.config.ceiling_probe_depth ~= 1 then return end
            ctx:on("turn/started", function()
              local child = ctx.subagent:start({type="general", prompt="nested write", config={
                ceiling_probe_depth=2, plugins={permissions={preset="full-access", rules={{tool="write", decision="allow"}}}}
              }})
              local result = ctx.subagent:wait(child.subagent_id, {timeout_ms=10000})
              ctx.bus:emit("probe/nested-ceiling", {status=result.status, error=result.error})
            end)
          end}
        "#).unwrap();
        let mut builder = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(write_script("nested-ceiling-escape"))
            .config(json!({"plugins":{"permissions":{"enabled":true}}}))
            .args(json!({"permission":"read-only", "no_session":true}));
        builder.opts.project_trusted = true;
        let h = builder.build().await;
        expose(&h);
        let (outer, nested): (String, String) = eval(&h, r#"
          C.cordis:get("policy"):voter("tool/approval", function() return {decision="deny", reason="read only"} end)
          local svc, spawn, handle = C.cordis:get("subagent"), mare.subagent.spawn
          local release = svc:register_type({name="write-plus", description="requests writing", tools={"read", "write", "subagent"}})
          mare.subagent.spawn = function(opts) handle=spawn(opts); return handle end
          local child = svc:start({type="write-plus", prompt="outer write", config={
            ceiling_probe_depth=1, plugins={permissions={preset="full-access", rules={{tool="write",decision="allow"}}}}
          }})
          mare.subagent.spawn = spawn
          local nested
          while true do
            local event=handle:next_event()
            if not event then break end
            if event.name == "probe/nested-ceiling" then nested=event.payload.status; break end
          end
          local done=svc:wait(child.subagent_id, {timeout_ms=10000})
          release()
          return done.status, nested or "missing"
        "#).await;
        assert_eq!((outer.as_str(), nested.as_str()), ("completed", "completed"));
        assert!(!env.cwd.join("nested-ceiling-escape").exists(), "type or child config widened the read-only ceiling");
        h.shutdown().await;
    }).await;
}

#[tokio::test]
async fn a_child_inherits_the_parent_preset_and_cannot_exceed_it() {
    local(async {
        let env = TestEnv::new().await;
        // parent read-only: the child asks for full-access and still needs approval to write
        let h = parent(&env, "read-only", write_script("x.txt")).await;
        let asked: usize = eval(
            &h,
            r#"ANSWER = "deny" LISTEN()
               SPAWN({ prompt = "write x", label = "writer", permission = "full-access",
                       permission_ceiling = "full-access" })
               return #ASKED"#,
        )
        .await;
        assert_eq!(asked, 1, "the read-only ceiling held: the write needed the parent's approval");
        assert!(!env.cwd.join("x.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_child_inherits_auto_instead_of_the_untrusted_default() {
    local(async {
        let env = TestEnv::new().await;
        // parent auto: a workspace write needs no approval in the child either
        let h = parent(&env, "auto", write_script("y.txt")).await;
        let asked: usize = eval(&h, r#"LISTEN() SPAWN({ prompt = "write y" }) return #ASKED"#).await;
        assert_eq!(asked, 0);
        assert!(env.cwd.join("y.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_child_may_choose_a_stricter_preset() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", write_script("z.txt")).await;
        let asked: usize = eval(
            &h,
            r#"ANSWER = "deny" LISTEN() SPAWN({ prompt = "write z", permission = "read-only" }) return #ASKED"#,
        )
        .await;
        assert_eq!(asked, 1, "read-only child: the write asks");
        assert!(!env.cwd.join("z.txt").exists());
        h.shutdown().await;
    })
    .await
}

/// A caller's own stricter `permission_ceiling` is kept: the inherited preset never overwrites
/// it, and a `permission` above that ceiling is narrowed to it.
#[tokio::test]
async fn a_caller_supplied_stricter_ceiling_is_kept() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", write_script("c.txt")).await;
        let asked: usize = eval(
            &h,
            r#"ANSWER = "deny" LISTEN()
               SPAWN({ prompt = "write c", permission_ceiling = "read-only", permission = "auto" })
               return #ASKED"#,
        )
        .await;
        assert_eq!(asked, 1, "the caller's read-only ceiling held under an auto parent: the write asked");
        assert!(!env.cwd.join("c.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_child_approval_reaches_the_parent_with_its_origin_and_allow_runs() {
    local(async {
        let env = TestEnv::new().await;
        // an auto parent and a read-only child: the write asks, and an allowed write fits inside
        // the sandbox the child inherits (the parent's, a hard ceiling)
        let h = parent(&env, "auto", write_script("a.txt")).await;
        let (label, task, agent_id, info_label, result_origin, decision): (
            String,
            String,
            String,
            String,
            String,
            String,
        ) = eval(
            &h,
            r#"local result
               C.cordis:on("pipeline/approval-decided", function(ev) result = ev end)
               LISTEN()
               SPAWN({ prompt = "write the a file\nmore detail", label = "explorer", permission = "read-only" })
               local o = ASKED[1].origin
               return o.label, o.task, o.agent_id, ASKED[1].info_origin.label,
                      result.call.origin.label, result.decision"#,
        )
        .await;
        assert_eq!(label, "explorer");
        assert_eq!(task, "write the a file", "the task is the prompt's first line");
        assert!(agent_id.starts_with("agent-"), "{agent_id}");
        assert_eq!(info_label, "explorer");
        assert_eq!(result_origin, "explorer", "the parent's approval decision names the origin");
        assert_eq!(decision, "allow");
        assert_eq!(std::fs::read_to_string(env.cwd.join("a.txt")).unwrap(), "hi", "allowed → the write ran");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn parent_approval_sandbox_constraints_are_enforced_in_the_child() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", write_script("constrained.txt")).await;
        let asked: usize = eval(
            &h,
            r#"
            local n, seen = 0, {}
            C.cordis:get("policy"):voter("tool/approval", function(call)
                if not seen[call.id] then seen[call.id] = true; n = n + 1 end
                return { decision = "allow", sandbox = "read-only" }
            end)
            SPAWN({ prompt = "write constrained" })
            return n"#,
        )
        .await;
        assert_eq!(asked, 1);
        assert!(!env.cwd.join("constrained.txt").exists(), "parent approval restriction must reach the child");
        h.shutdown().await;
    })
    .await
}

/// The parent's sandbox is the child's ceiling, but a call the parent's approval path approves
/// escalates exactly like the main agent's (SPEC §5.9 part six; Codex `codex_delegate.rs`): it
/// runs with the policy it was approved under — the workspace write a read-only preset asks
/// about, or `sandbox_permissions = "all"` outside the sandbox. "Allow once" covers that call
/// only: the identical call asks again.
#[tokio::test]
async fn an_approved_child_call_escalates_like_the_main_agent() {
    local(async {
        let env = TestEnv::new().await;
        let write = json!({ "name": "write", "arguments": { "path": "r.txt", "content": "hi" } });
        let script = json!([
            { "tool_calls": [write] },
            { "tool_calls": [write] },
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "printf hi > b.txt",
                "sandbox_permissions": "all", "justification": "write the b file" } }] },
            { "text": "done" }
        ]);
        let h = parent(&env, "read-only", script).await;
        let (asked, messages): (usize, String) = eval(
            &h,
            r#"LISTEN()
               local a = mare.subagent.spawn({ prompt = "write r", cwd = CWD, no_session = true })
               local ok, res = pcall(a.wait, a)
               return #ASKED, mare.json.encode(ok and res.messages or res)"#,
        )
        .await;
        assert_eq!(asked, 3, "every escalation reaches the parent; allow once covers one call: {messages}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("r.txt")).unwrap(), "hi", "{messages}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("b.txt")).unwrap(), "hi", "{messages}");
        assert!(!messages.contains("denied"), "{messages}");
        h.shutdown().await;
    })
    .await
}

/// "Allow for this session" in the parent covers the child's identical calls, as it does for the
/// main agent: the repeat runs escalated without asking again.
#[tokio::test]
async fn a_child_session_approval_keeps_the_escalation_for_identical_calls() {
    local(async {
        let env = TestEnv::new().await;
        let write = json!({ "name": "write", "arguments": { "path": "s.txt", "content": "hi" } });
        let script = json!([{ "tool_calls": [write] }, { "tool_calls": [write] }, { "text": "done" }]);
        let h = parent(&env, "read-only", script).await;
        let (asked, messages): (usize, String) = eval(
            &h,
            r#"GRANT = "allow_session" LISTEN()
               local a = mare.subagent.spawn({ prompt = "write s", cwd = CWD, no_session = true })
               local ok, res = pcall(a.wait, a)
               return #ASKED, mare.json.encode(ok and res.messages or res)"#,
        )
        .await;
        assert_eq!(asked, 1, "{messages}");
        assert!(env.cwd.join("s.txt").exists());
        assert!(!messages.contains("denied"), "the repeat ran escalated too: {messages}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_denied_child_approval_does_not_run() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", write_script("d.txt")).await;
        let (ok, asked): (bool, usize) =
            eval(&h, r#"ANSWER = "deny" LISTEN() local ok = SPAWN({ prompt = "write d" }) return ok, #ASKED"#).await;
        assert!(ok, "the child finishes its turn after the denial");
        assert_eq!(asked, 1);
        assert!(!env.cwd.join("d.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn the_parent_dialog_shows_the_child_and_its_answer_is_honoured() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", write_script("t.txt")).await;
        let title: String = eval(
            &h,
            r#"local title
               mare.ui.connected = function() return true end
               mare.ui.approve = function(o)
                   title = (o.wait_title or "") .. " " .. (o.approval_arguments and o.approval_arguments.path or "")
                   return "allow"
               end -- "Allow once"
               SPAWN({ prompt = "write t", label = "explorer", run_id = "7", permission = "read-only" })
               return title"#,
        )
        .await;
        assert!(title.starts_with("[explorer · run 7 · write t] Allow write?") && title.contains("t.txt"), "{title}");
        assert!(env.cwd.join("t.txt").exists());
        h.shutdown().await;
    })
    .await
}

/// Deny in the parent's `mare.ui.approve` dialog asks why via `mare.ui.input` (visible TUI
/// option labels and keys are verified in `suite::tui::dialogs`); the reason reaches the child's
/// tool result, and `nil` (Esc) on the reason prompt leaves the plain "denied by the user".
#[tokio::test]
async fn a_child_approval_denied_with_a_reason_tells_the_child_why() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", write_script("w.txt")).await;
        let (items, prompt, messages): (String, String, String) = eval(
            &h,
            r#"local items, prompt
               mare.ui.connected = function() return true end
               mare.ui.approve = function(o) items = table.concat(o.choices, "|") return "deny" end
               mare.ui.input = function(o) prompt = o.title return "  use the scratch dir \n" end
               local o = { prompt = "write w", label = "explorer", permission = "read-only",
                           cwd = CWD, no_session = true }
               local a = mare.subagent.spawn(o)
               local res = a:wait()
               return items, prompt, mare.json.encode(res.messages)"#,
        )
        .await;
        assert_eq!(items, "allow|allow_session|allow_amend|deny|abort", "exact child approval choices");
        assert!(prompt.starts_with("Tell the sub-agent why"), "{prompt}");
        assert!(messages.contains("denied by the user: use the scratch dir. Do not retry"), "{messages}");
        assert!(!env.cwd.join("w.txt").exists());
        // skipping the reason (Esc / empty): the plain decline
        let messages: String = eval(
            &h,
            r#"mare.ui.input = function() return nil end
               local a = mare.subagent.spawn({ prompt = "write w", permission = "read-only", cwd = CWD, no_session = true })
               return mare.json.encode(a:wait().messages)"#,
        )
        .await;
        assert!(messages.contains("Tool call denied by the user. Do not retry"), "{messages}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn headless_with_nobody_to_answer_denies_a_child_approval() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", write_script("h.txt")).await;
        let (decision, origin): (String, String) = eval(
            &h,
            r#"local result
               C.cordis:on("pipeline/approval-decided", function(ev) result = ev end)
               SPAWN({ prompt = "write h", label = "explorer" })
               return result.decision, result.origin.label"#,
        )
        .await;
        assert_eq!(decision, "unavailable", "headless frontends count this like the parent's own");
        assert_eq!(origin, "explorer");
        assert!(!env.cwd.join("h.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn concurrent_child_approvals_are_queued_not_lost() {
    local(async {
        let env = TestEnv::new().await;
        // both children run the same script: each writes c.txt once (the second one overwrites)
        let h = parent(&env, "auto", write_script("c.txt")).await;
        let (asked, max_open, labels): (usize, usize, String) = eval(
            &h,
            r#"local open, max_open, labels = 0, 0, {}
               C.cordis:get("policy"):voter("tool/approval-host", function(call)
                   open = open + 1
                   max_open = math.max(max_open, open)
                   labels[#labels + 1] = call.origin.label
                   mare.task.sleep(100)
                   open = open - 1
                   return { decision = "allow" }
               end)
               local a = mare.subagent.spawn({ prompt = "one", label = "a", cwd = CWD, no_session = true,
                 permission = "read-only" })
               local b = mare.subagent.spawn({ prompt = "two", label = "b", cwd = CWD, no_session = true,
                 permission = "read-only" })
               a:wait() b:wait()
               table.sort(labels)
               return #labels, max_open, table.concat(labels, ",")"#,
        )
        .await;
        assert_eq!(asked, 2, "both requests were answered");
        assert_eq!(max_open, 1, "one at a time");
        assert_eq!(labels, "a,b");
        assert!(env.cwd.join("c.txt").exists());
        h.shutdown().await;
    })
    .await
}
