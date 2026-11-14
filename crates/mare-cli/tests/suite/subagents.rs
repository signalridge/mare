//! Sub-agents (`mare.agent.spawn`) and permissions (SPEC §5.9 part six): a child inherits the
//! parent's preset as its ceiling and may only be stricter; its approval requests bubble up to the
//! parent's approval path, labelled with their origin, and are honoured; headless with nobody to
//! answer denies.

use crate::common::*;
use serde_json::{Value, json};

/// the child writes `file`, then finishes
fn write_script(file: &str) -> Value {
    json!([
        { "tool_calls": [{ "name": "write", "arguments": { "path": file, "content": "hi" } }] },
        { "text": "done" }
    ])
}

/// A parent host (permissions on, trusted project) at `preset`; the child shares the faux script.
async fn parent(env: &TestEnv, preset: &str, script: Value) -> std::sync::Arc<mare_host::Host> {
    parent_with(env, preset, script, json!([])).await
}

/// `parent` with these built-ins turned off.
async fn parent_with(env: &TestEnv, preset: &str, script: Value, disabled: Value) -> std::sync::Arc<mare_host::Host> {
    let mut b = env
        .host()
        .faux(script)
        .config(json!({ "plugins": { "permissions": { "enabled": true } }, "builtins": { "disabled": disabled } }))
        .args(json!({ "no_session": true, "permission": preset }));
    b.opts.project_trusted = true;
    let h = b.build().await;
    expose(&h);
    global(&h, "CWD", env.cwd.to_string_lossy().to_string());
    global(&h, "P", h.service_table("permissions").unwrap());
    // SPAWN(opts) runs a child to the end in this workspace (no session of its own)
    exec(
        &h,
        r#"function SPAWN(o)
               o.cwd, o.no_session = CWD, true
               local a = mare.agent.spawn(o)
               return pcall(a.wait, a)
           end
           -- the parent's approval listener: records each request and answers with ANSWER
           ASKED = {}
           ANSWER = "allow"
           function LISTEN()
               C:on("tool/approval", function(call, info)
                   ASKED[#ASKED + 1] = { tool = call.name, origin = call.origin, info_origin = info.origin }
                   return { decision = ANSWER, grant = GRANT }
               end)
           end"#,
    )
    .await;
    h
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
               C:on("tool/approval-result", function(ev) result = ev end)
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
        assert_eq!(result_origin, "explorer", "the parent's tool/approval-result names the origin");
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
            local n = 0
            C:on("tool/approval", function() n = n + 1; return { decision = "allow", sandbox = "read-only" } end)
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
               local a = mare.agent.spawn({ prompt = "write r", cwd = CWD, no_session = true })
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
               local a = mare.agent.spawn({ prompt = "write s", cwd = CWD, no_session = true })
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
               mare.ui.select = function(o) title = o.title return 1 end -- "Allow once"
               SPAWN({ prompt = "write t", label = "explorer", run_id = "7", permission = "read-only" })
               return title"#,
        )
        .await;
        assert!(title.starts_with("[explorer · run 7 · write t] Allow write: t.txt"), "{title}");
        assert!(env.cwd.join("t.txt").exists());
        h.shutdown().await;
    })
    .await
}

/// Deny in the parent's dialog asks why (as the main approval box does); the reason reaches the
/// child's tool result. Esc on the reason prompt leaves the plain "denied by the user".
#[tokio::test]
async fn a_child_approval_denied_with_a_reason_tells_the_child_why() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", write_script("w.txt")).await;
        let (items, prompt, messages): (String, String, String) = eval(
            &h,
            r#"local items, prompt
               mare.ui.connected = function() return true end
               mare.ui.select = function(o) items = table.concat(o.items, "|") return nil, nil, "n" end
               mare.ui.input = function(o) prompt = o.title return "  use the scratch dir \n" end
               local o = { prompt = "write w", label = "explorer", permission = "read-only",
                           cwd = CWD, no_session = true }
               local a = mare.agent.spawn(o)
               local res = a:wait()
               return items, prompt, mare.json.encode(res.messages)"#,
        )
        .await;
        assert!(items.contains("Deny, and tell the sub-agent why (n)"), "{items}");
        assert!(prompt.starts_with("Tell the sub-agent why"), "{prompt}");
        assert!(messages.contains("denied by the user: use the scratch dir. Do not retry"), "{messages}");
        assert!(!env.cwd.join("w.txt").exists());
        // skipping the reason (Esc / empty): the plain decline
        let messages: String = eval(
            &h,
            r#"mare.ui.input = function() return nil end
               local a = mare.agent.spawn({ prompt = "write w", permission = "read-only", cwd = CWD, no_session = true })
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
               C:on("tool/approval-result", function(ev) result = ev end)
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
               C:on("tool/approval", function(call)
                   open = open + 1
                   max_open = math.max(max_open, open)
                   labels[#labels + 1] = call.origin.label
                   mare.task.sleep(100)
                   open = open - 1
                   return { decision = "allow" }
               end)
               local a = mare.agent.spawn({ prompt = "one", label = "a", cwd = CWD, no_session = true,
                 permission = "read-only" })
               local b = mare.agent.spawn({ prompt = "two", label = "b", cwd = CWD, no_session = true,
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

/// the child runs `touch <file>` asking for `all`, then finishes
fn touch_script(file: &str) -> Value {
    json!([
        { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("touch {file}"),
            "sandbox_permissions": "all", "justification": "make the file" } }] },
        { "text": "done" }
    ])
}

/// the shared rules file of `env`, as JSON
fn rules_file(env: &TestEnv) -> Value {
    let file = env.home.path().join("state/permissions.json");
    std::fs::read_to_string(&file).map(|s| serde_json::from_str(&s).unwrap()).unwrap_or(Value::Null)
}

/// "Always allow" in a sub-agent's approval saves the rule the child proposed, unchanged, like
/// Codex (`codex_delegate.rs:519`/`:576` forwards the proposed amendment, `handlers.rs:381`
/// persists it): the parent's dialog shows that rule's own fields ("don't ask again for commands
/// that start with …", Codex `approval_overlay.rs:855`) and exactly the object shown is written —
/// not the child's description, and no amendment arriving later with a sub-agent's call.
#[tokio::test]
async fn a_child_always_allow_saves_exactly_the_rule_the_dialog_showed() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", touch_script("made.txt")).await;
        let (item, token): (String, i64) = eval(
            &h,
            r#"local item, token
               C:on("tool/approval-result", function(ev) token = ev.rule_token end)
               mare.ui.connected = function() return true end
               mare.ui.select = function(o)
                   for _, it in ipairs(o.items) do
                       if it:find("(A)", 1, true) then item = it end
                   end
                   return nil, nil, "A" -- remember
               end
               SPAWN({ prompt = "touch", label = "one", permission = "read-only" })
               return item, token"#,
        )
        .await;
        let doc = rules_file(&env);
        let rules = doc["rules"].as_array().expect("saved").clone();
        assert_eq!(rules.len(), 1, "{doc}");
        let rule = &rules[0];
        let cwd = rule["cwd"].as_str().unwrap();
        let deny = rule["deny_args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(
            item,
            format!(
                "Allow and remember (A): don't ask again for commands that start with `touch made.txt`, \
                 with `all` access, in {cwd} (not with {})",
                deny.join(" ")
            )
        );
        let mut keys: Vec<&str> = rule.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["argv", "cwd", "decision", "deny_args", "expires", "scope"], "no description: {rule}");
        assert_eq!(
            (&rule["argv"], &rule["scope"], &rule["decision"], &rule["expires"]),
            (&json!(["touch", "made.txt"]), &json!("all"), &json!("allow"), &json!("never"))
        );
        // a different amendment arriving afterwards with a sub-agent's call — under the spent
        // token, or none — is not saved
        global(&h, "TOKEN", token);
        exec(
            &h,
            r#"for _, t in ipairs({ TOKEN, TOKEN + 1, false }) do
                   C:emit("tool/approval-result", {
                       call = { name = "bash", origin = { label = "one" }, arguments = { command = "rm -rf x" } },
                       decision = "allow_amend", rule_token = t or nil,
                       amendment = { argv = { "rm" }, decision = "allow", scope = "all" } })
               end"#,
        )
        .await;
        assert_eq!(rules_file(&env)["rules"], json!([rule]), "only the shown rule");
        h.shutdown().await;
    })
    .await
}

/// A rule saved from one child escalates every child sharing the parent's configuration (Codex
/// 5548c95d66: the child uses the parent's exec policy, `agent/control.rs:648-653`, and an allow
/// match runs with `bypass_sandbox`, `exec_policy.rs:413-427`): the second child isn't asked and
/// its call runs past its read-only ceiling with the rule's scope.
#[tokio::test]
async fn a_shared_allow_escalates_a_second_child() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", touch_script("made.txt")).await;
        let dialogs: usize = eval(
            &h,
            r#"N = 0
               mare.ui.connected = function() return true end
               mare.ui.select = function() N = N + 1 return nil, nil, "A" end -- remember
               SPAWN({ prompt = "touch", label = "one" })
               return N"#,
        )
        .await;
        assert_eq!(dialogs, 1);
        std::fs::remove_file(env.cwd.join("made.txt")).expect("the first child's approved call ran");
        let (dialogs, messages, parent_vote): (usize, String, String) = eval(
            &h,
            r#"local a = mare.agent.spawn({ prompt = "touch", label = "two", cwd = CWD, no_session = true })
               local v = P:check(nil, { name = "bash", arguments = { command = "touch made.txt",
                   sandbox_permissions = "all", justification = "x" } }, { side_effect = "external" })
               return N, mare.json.encode(a:wait().messages), v.decision"#,
        )
        .await;
        assert_eq!(dialogs, 1, "the second child used the shared rule");
        assert_eq!(parent_vote, "allow", "the parent sees the child's rule");
        assert!(env.cwd.join("made.txt").exists(), "it ran escalated, not capped at read-only: {messages}");
        h.shutdown().await;
    })
    .await
}

/// Under a shared allow a deny rule still refuses the command, and under a ceiling that restricts
/// reads the escalation widens only what the rule grants and stays sandboxed (Codex
/// `sandboxing.rs:246-252`: a deny-read policy is never run unsandboxed; the denied reads
/// themselves: `suite::deny_read`).
#[tokio::test]
async fn deny_rules_and_read_restrictions_still_hold_under_a_shared_allow() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.home.path().join("state")).unwrap();
        std::fs::write(
            env.home.path().join("state/permissions.json"),
            json!({ "version": 1, "rules": [
                { "tool": "write", "decision": "allow" },
                { "argv": ["touch"], "decision": "allow", "scope": "all" },
                { "argv": ["touch", "blocked.txt"], "decision": "forbidden" },
            ] })
            .to_string(),
        )
        .unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "w.txt", "content": "hi" } }] },
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "touch blocked.txt",
                "sandbox_permissions": "all", "justification": "x" } }] },
            { "text": "done" }
        ]);
        let h = parent(&env, "read-only", script).await;
        let (asked, messages): (usize, String) = eval(
            &h,
            r#"LISTEN()
               local a = mare.agent.spawn({ prompt = "go", cwd = CWD, no_session = true })
               return #ASKED, mare.json.encode(a:wait().messages)"#,
        )
        .await;
        assert_eq!(asked, 0, "{messages}");
        assert!(env.cwd.join("w.txt").exists(), "the shared tool rule escalated the write: {messages}");
        assert!(messages.contains("forbidden by a permission rule"), "{messages}");
        assert!(!env.cwd.join("blocked.txt").exists());
        // the same shared rule under a ceiling that restricts reads: the write is granted (the
        // workspace is readable), sandboxed with the reads kept
        std::fs::remove_file(env.cwd.join("w.txt")).unwrap();
        let messages: String = eval(
            &h,
            r#"mare.proc.sandbox.set_current({ level = "read-only", restrict_read = true, readable = { CWD } })
               local a = mare.agent.spawn({ prompt = "go", cwd = CWD, no_session = true })
               return mare.json.encode(a:wait().messages)"#,
        )
        .await;
        assert!(env.cwd.join("w.txt").exists(), "{messages}");
        assert!(messages.contains("forbidden by a permission rule"), "{messages}");
        h.shutdown().await;
    })
    .await
}

/// Rules a child gets from its spawn-time `config` aren't the parent's: the child doesn't share
/// the parent's configuration and stays capped by its ceiling.
#[tokio::test]
async fn spawn_time_permission_rules_stay_capped() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", write_script("cap.txt")).await;
        let (asked, messages): (usize, String) = eval(
            &h,
            r#"LISTEN()
               local a = mare.agent.spawn({ prompt = "write", cwd = CWD, no_session = true,
                   config = { plugins = { permissions = { rules = { { tool = "write", decision = "allow" } } } } } })
               return #ASKED, mare.json.encode(a:wait().messages)"#,
        )
        .await;
        assert_eq!(asked, 0, "the child's own rule allowed it: {messages}");
        assert!(!env.cwd.join("cap.txt").exists(), "capped at read-only: {messages}");
        h.shutdown().await;
    })
    .await
}

/// Two children ask for the same call. A remembered allow resolves the queued request like a
/// fresh call; a deny arriving while the first dialog is open voids that approval and also denies
/// the queued request (not Kimi's "same action, approve the rest", `approval/controller.ts:14-25`).
#[tokio::test]
async fn a_queued_child_request_is_resolved_like_a_fresh_call() {
    for deny in [false, true] {
        local(async {
            let env = TestEnv::new().await;
            let h = parent(&env, "read-only", touch_script("q.txt")).await;
            global(&h, "DENY", deny);
            let (dialogs, results): (usize, String) = eval(
                &h,
                r#"local n, pending, results = 0, 0, {}
                   C:on("agent/approval-queue", function(ev) pending = #ev.pending end)
                   C:on("tool/approval-result", function(ev)
                       results[#results + 1] = ev.source .. ":" .. ev.decision
                   end)
                   mare.ui.connected = function() return true end
                   mare.ui.select = function()
                       n = n + 1
                       for _ = 1, 200 do -- the other child's request queues up behind this one
                           if pending > 0 then break end
                           mare.task.sleep(10)
                       end
                       if DENY then
                           mare.fs.write(mare.paths.state .. "/permissions.json", mare.json.encode({ version = 1,
                               rules = { { argv = { "touch", "q.txt" }, decision = "forbidden" } } }))
                       end
                       return nil, nil, "A" -- remember
                   end
                   local a = mare.agent.spawn({ prompt = "one", label = "a", cwd = CWD, no_session = true })
                   local b = mare.agent.spawn({ prompt = "two", label = "b", cwd = CWD, no_session = true })
                   a:wait() b:wait()
                   return n, table.concat(results, " ")"#,
            )
            .await;
            assert_eq!(dialogs, 1, "{results}");
            let results_expected = if deny { "user:deny rule:deny" } else { "user:allow_amend rule:allow" };
            assert_eq!(results, results_expected);
            h.shutdown().await;
        })
        .await
    }
}

/// "Allow for this session" and session-scoped rules from a child stay with that child: nothing
/// reaches the parent's session or the shared rules file; a rule the child offers that doesn't
/// match its call (a forged amendment) is never saved.
#[tokio::test]
async fn a_child_session_grant_and_a_forged_rule_stay_out_of_the_shared_table() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", write_script("l.txt")).await;
        let parent_vote: String = eval(
            &h,
            r#"mare.ui.connected = function() return true end
               mare.ui.select = function() return nil, nil, "A" end -- "allow all write calls this session"
               SPAWN({ prompt = "write l", label = "one" })
               return P:check(nil, { name = "write", arguments = { path = "l.txt", content = "x" } },
                   { side_effect = "write" }).decision"#,
        )
        .await;
        assert_eq!(parent_vote, "ask", "the child's session rule didn't reach the parent");
        assert!(env.cwd.join("l.txt").exists());
        // a forged amendment arriving with a child's call: `rm` for a `touch` call
        exec(
            &h,
            r#"C:emit("tool/approval-result", {
                   call = { name = "bash", origin = { label = "x" }, arguments = { command = "touch a" } },
                   decision = "allow_amend",
                   amendment = { argv = { "rm" }, decision = "allow", scope = "all" } })"#,
        )
        .await;
        assert!(!env.home.path().join("state/permissions.json").exists(), "nothing was saved");
        h.shutdown().await;
    })
    .await
}

/// Concurrent sub-agent approvals: one dialog at a time, in order; while one is open the others
/// are announced as waiting (`agent/approval-queue`, the TUI's "approval needed: <child> (+N)"
/// line; Codex `pending_thread_approvals.rs`), and the dialog's title names the child.
#[tokio::test]
async fn waiting_child_approvals_are_announced_while_one_dialog_is_open() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", write_script("q.txt")).await;
        let seen: String = eval(
            &h,
            r#"local pending, seen = {}, {}
               C:on("agent/approval-queue", function(ev)
                   pending = {}
                   for _, o in ipairs(ev.pending) do pending[#pending + 1] = o.label end
               end)
               mare.ui.connected = function() return true end
               mare.ui.select = function(o)
                   -- the first dialog waits until the other child's request has queued up
                   for _ = 1, 200 do
                       if #seen > 0 or #pending > 0 then break end
                       mare.task.sleep(10)
                   end
                   seen[#seen + 1] = o.title:match("^%[(%a)") .. ":" .. table.concat(pending, ",")
                   return 1
               end
               local a = mare.agent.spawn({ prompt = "one", label = "a", cwd = CWD, no_session = true,
                 permission = "read-only" })
               local b = mare.agent.spawn({ prompt = "two", label = "b", cwd = CWD, no_session = true,
                 permission = "read-only" })
               a:wait() b:wait()
               return table.concat(seen, " ")"#,
        )
        .await;
        // whichever asked first: its dialog lists the other as waiting; the second lists nobody
        assert!(seen == "a:b b:" || seen == "b:a a:", "{seen}");
        h.shutdown().await;
    })
    .await
}

/// Headless (no UI, no approval listener): a child's approval is denied without any dialog, the
/// child's tool result says nobody could answer, and the parent reports `unavailable` (what
/// headless exit code 3 counts).
#[tokio::test]
async fn headless_child_approval_is_denied_without_a_dialog() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", write_script("n.txt")).await;
        let (dialogs, decision, messages): (usize, String, String) = eval(
            &h,
            r#"local n, result = 0, nil
               mare.ui.connected = function() return false end
               mare.ui.select = function() n = n + 1 return 1 end
               C:on("tool/approval-result", function(ev) result = ev end)
               local a = mare.agent.spawn({ prompt = "write n", cwd = CWD, no_session = true })
               local res = a:wait()
               return n, result.decision, mare.json.encode(res.messages)"#,
        )
        .await;
        assert_eq!(dialogs, 0);
        assert_eq!(decision, "unavailable");
        assert!(messages.contains("nobody can answer"), "{messages}");
        assert!(!env.cwd.join("n.txt").exists());
        h.shutdown().await;
    })
    .await
}

/// The dialog is a plugin (`agent-approvals`) and the host stays fail-closed without it (dsh
/// `ApprovalService`: no answerer, a throwing one or a rogue answer is `unavailable`): turned off,
/// failing, or answering outside the closed set of choices, the request is denied as
/// `unavailable` with the reason in the child's tool result — never approved.
#[tokio::test]
async fn without_a_working_approval_dialog_a_child_request_is_unavailable() {
    // (built-ins off, Lua run before the child asks)
    let cases = [
        (json!(["agent-approvals"]), "", "no approval dialog answered"),
        (json!([]), r#"mare.ui.select = function() error("boom") end"#, "no approval dialog answered"),
        (
            json!([]),
            r#"C:on("agent/approval-dialog", function() return "allow" end, { priority = 100 })"#,
            "returned an invalid answer",
        ),
        (
            json!([]),
            r#"C:on("agent/approval-dialog", function() return { choice = "yes" } end, { priority = 100 })"#,
            "returned an invalid answer",
        ),
    ];
    for (disabled, setup, why) in cases {
        local(async {
            let env = TestEnv::new().await;
            let h = parent_with(&env, "read-only", write_script("u.txt"), disabled).await;
            exec(&h, &format!("mare.ui.connected = function() return true end {setup}")).await;
            let (decision, messages): (String, String) = eval(
                &h,
                r#"local result
                   C:on("tool/approval-result", function(ev) result = ev end)
                   local a = mare.agent.spawn({ prompt = "write u", cwd = CWD, no_session = true })
                   local res = a:wait()
                   return result.decision, mare.json.encode(res.messages)"#,
            )
            .await;
            assert_eq!(decision, "unavailable", "{setup}");
            assert!(messages.contains(why), "{setup}: {messages}");
            assert!(!env.cwd.join("u.txt").exists(), "{setup}");
            h.shutdown().await;
        })
        .await
    }
}

/// A plugin can replace the dialog (a higher-priority `agent/approval-dialog` listener). What it
/// gets as `rule` is what "remember" stores, field for field; an amendment in its answer is
/// ignored — the host keeps its own snapshot.
#[tokio::test]
async fn a_replacing_dialog_shows_the_rule_that_is_stored_and_cannot_swap_it() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", touch_script("r.txt")).await;
        let shown: String = eval(
            &h,
            r#"local shown
               mare.ui.connected = function() return true end
               C:on("agent/approval-dialog", function(ev)
                   shown = mare.json.encode(ev.rule)
                   return { choice = "allow_amend",
                            amendment = { argv = { "rm" }, decision = "allow", scope = "all" } }
               end, { priority = 100 })
               SPAWN({ prompt = "touch", label = "one" })
               return shown"#,
        )
        .await;
        let shown: Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(rules_file(&env)["rules"], json!([shown]), "the stored rule is the shown one");
        assert_eq!(shown["argv"], json!(["touch", "r.txt"]));
        assert!(env.cwd.join("r.txt").exists());
        h.shutdown().await;
    })
    .await
}

/// Real children with the same label start in the reverse order of their transcript files.
/// Manual transcripts stay separate; each approval follows its host-owned transcript.
#[tokio::test]
async fn same_named_children_keep_their_transcript_and_approval_identity() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .faux(write_script("identity.txt"))
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "permission": "auto" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let seen: String = eval(
            &h,
            r#"
            local ctx = { session = {
              info = function() return S:info(C) end,
              children = function() return S:children(C) end,
            } }
            function ctx:on(n, f) C:on(n, f) end
            local store = require("agents.store")(ctx)
            local one = S:child(C, {run_id="r1", seq=1, label="same"})
            local two = S:child(C, {run_id="r1", seq=2, label="same"})
            local seen = {}
            C:on("tool/approval", function(call)
              local snap = store.snapshot()
              local origin = call.origin
              assert(origin.parent_session == S:info(C).id)
              for _, m in ipairs(snap.members) do
                if m.waiting == 0 then
                  assert(m.live_id == origin.id and m.path and not m.unassociated)
                  assert(m.child_session_id == origin.child_session_id)
                  seen[#seen+1] = origin.task .. ":bound"
                end
              end
              return {decision="deny"}
            end)
            local b = mare.agent.spawn({prompt="two", label="same", run_id="r1", seq=2,
                cwd=CWD, no_session=true, permission="read-only"})
            local a = mare.agent.spawn({prompt="one", label="same", run_id="r1", seq=1,
                cwd=CWD, no_session=true, permission="read-only"})
            a:wait() b:wait()
            one.close() two.close()
            table.sort(seen)
            return table.concat(seen, ",")
        "#,
        )
        .await;
        assert_eq!(seen, "one:bound,two:bound");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn approval_without_identity_is_shown_separately_and_cleared_by_request_id() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", json!([])).await;
        exec(
            &h,
            r#"
            local ctx = {}
            function ctx:on(n, f) C:on(n, f) end
            local store = require("agents.store")(ctx)
            C:emit("agent/child-start", {id=1, label="same"})
            C:emit("agent/child-approval", {origin={label="same", run_id="r1"}, request_id=10})
            local snap = store.snapshot()
            assert(#snap.members == 2 and snap.waiting == 1)
            assert(snap.members[1].waiting == nil)
            assert(snap.members[2].waiting == 0 and snap.members[2].unassociated)
            C:emit("tool/approval-result", {child_approval_id=11, call={id="same-call", origin={label="same"}}})
            assert(store.snapshot().waiting == 1)
            C:emit("tool/approval-result", {child_approval_id=10, call={id="same-call", origin={label="same"}}})
            assert(store.snapshot().waiting == 0)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn duplicate_workflow_coordinates_do_not_merge_or_assign_outcomes() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            local ctx = {session = {
              info = function() return S:info(C) end,
              children = function() return S:children(C) end,
            }}
            function ctx:on(n, f) C:on(n, f) end
            local store = require("agents.store")(ctx)
            local one = S:child(C, {run_id="r1", seq=1, label="one"})
            local two = S:child(C, {run_id="r1", seq=1, label="two"})
            local three = S:child(C, {run_id="r2", seq=1, label="one"})
            one.close() two.close() three.close()
            C:emit("workflow/agent-end", {run_id="r1", seq=1, ok=false})
            local parent = S:info(C)
            C:emit("agent/child-start", {id=20, label="one", run_id="r1", seq=1,
                child_session_id=one.id, parent_session=parent.id, parent_generation=parent.generation})
            C:emit("agent/child-end", {id=20, ok=false,
                parent_session=parent.id, parent_generation=parent.generation})
            local snap = store.snapshot()
            assert(#snap.members == 4)
            local keys = {}
            for _, m in ipairs(snap.members) do
              assert(not keys[m.key] and m.unassociated)
              keys[m.key] = true
              if m.path then assert(m.state == "done") else assert(m.state == "failed") end
            end
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn late_child_events_stay_with_the_session_that_started_them() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", json!([])).await;
        exec(
            &h,
            r#"
            local sid, gen = "old", "old-gen"
            local ctx = {session = {info = function() return {id=sid, generation=gen} end,
                                    children = function() return {} end}}
            function ctx:on(n, f) C:on(n, f) end
            local store = require("agents.store")(ctx)
            C:emit("agent/child-start", {id=100, label="same", parent_session="old", parent_generation="old-gen"})
            sid, gen = "new", "new-gen"
            C:emit("agent/child-start", {id=101, label="same", parent_session="new", parent_generation="new-gen"})
            C:emit("agent/child-start", {id=102, label="same", parent_session="old", parent_generation="old-gen"})
            C:emit("agent/child-end", {id=100, ok=false})
            C:emit("agent/child-approval", {origin={id=100, label="same", parent_session="old", parent_generation="old-gen"}, request_id=9})
            C:emit("agent/approval-queue", {pending={{id=102, label="same", parent_session="old", parent_generation="old-gen"}}})
            local snap = store.snapshot()
            assert(#snap.members == 1 and snap.members[1].live_id == 101)
            assert(snap.members[1].state == "running" and snap.waiting == 0)
            sid, gen = "old", "new-gen"
            assert(#store.snapshot().members == 0)
            gen = "old-gen"
            snap = store.snapshot()
            assert(#snap.members == 2 and snap.waiting == 2)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

/// The host owns both transcripts and their bindings, even if callers repeat or forge metadata.
#[tokio::test]
async fn host_records_and_binds_same_named_concurrent_children() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .faux(write_script("bound.txt"))
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "permission": "auto" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let count: usize = eval(
            &h,
            r#"
            local ctx = {session = {info=function() return S:info(C) end,
                                    children=function() return S:children(C) end}}
            function ctx:on(n, f) C:on(n, f) end
            local store = require("agents.store")(ctx)
            local seen = {}
            assert(S:info(C).path == nil)
            C:on("tool/approval", function(call)
              local origin = call.origin
              assert(origin.child_session_id and origin.child_session_id ~= "forged")
              for _, m in ipairs(store.snapshot().members) do
                if m.waiting == 0 then
                  assert(m.path and not m.unassociated and m.live_id == origin.id)
                  assert(m.child_session_id == origin.child_session_id)
                  seen[origin.child_session_id] = true
                end
              end
              return {decision="deny"}
            end)
            local a = mare.agent.spawn({prompt="first", label="same", run_id="repeat", seq=1,
                child_session_id="forged", cwd=CWD, no_session=true, permission="read-only"})
            local b = mare.agent.spawn({prompt="second", label="same", run_id="repeat", seq=1,
                child_session_id="forged", cwd=CWD, no_session=true, permission="read-only"})
            assert(S:info(C).path ~= nil)
            a:wait() b:wait()
            local snap = store.snapshot()
            assert(#snap.members == 2)
            local n = 0
            for _, m in ipairs(snap.members) do
              assert(m.path and m.state == "done" and not m.unassociated)
              local entries = mare.store.read(m.path)
              assert(entries[1].id == m.child_session_id and #entries >= 4)
              if seen[m.child_session_id] then n = n + 1 end
            end
            return n
        "#,
        )
        .await;
        assert_eq!(count, 2);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn real_child_approval_and_end_do_not_cross_a_session_switch() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .faux(write_script("switch.txt"))
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "permission": "auto" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            local ctx = {session = {info=function() return S:info(C) end,
                                    children=function() return S:children(C) end}}
            function ctx:on(n, f) C:on(n, f) end
            local store = require("agents.store")(ctx)
            local awaiting, release = false, false
            C:on("tool/approval", function()
              awaiting = true
              while not release do mare.task.sleep(10) end
              return {decision="deny"}
            end)
            local a = mare.agent.spawn({prompt="old", label="same", cwd=CWD,
                no_session=true, permission="read-only"})
            local old = S:info(C)
            for _ = 1, 500 do if awaiting then break end mare.task.sleep(10) end
            assert(awaiting and store.snapshot().waiting == 1)
            S:new(C)
            local new = S:info(C)
            assert(new.id ~= old.id and new.generation ~= old.generation)
            assert(#store.snapshot().members == 0 and store.snapshot().waiting == 0)
            local deleted, err = mare.store.delete(old.path)
            assert(not deleted and err:find("already open"))
            S:load(C, old.path)
            local resumed = S:info(C)
            assert(resumed.id == old.id and resumed.generation ~= old.generation)
            local snap = store.snapshot()
            assert(#snap.members == 1 and snap.members[1].unassociated and snap.waiting == 0)
            release = true
            a:wait()
            mare.task.sleep(20)
            snap = store.snapshot()
            assert(#snap.members == 1 and snap.members[1].unassociated and snap.waiting == 0)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn an_ephemeral_parent_does_not_create_a_child_transcript() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", json!([{ "text": "done" }])).await;
        let (n, path): (usize, Option<String>) = eval(
            &h,
            r#"
            local a = mare.agent.spawn({prompt="ephemeral", label="same", cwd=CWD, no_session=true})
            a:wait()
            return #S:children(C), S:info(C).path
        "#,
        )
        .await;
        assert_eq!(n, 0);
        assert!(path.is_none());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn resumed_session_in_another_directory_keeps_its_children_with_the_parent() {
    local(async {
        let env = TestEnv::new().await;
        let parent_path = env.write_session("foreign.jsonl", &[]);
        let other = env.work.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let mut b = env.host().faux(json!([{ "text": "done" }]));
        b.opts.cwd = other.clone();
        let h = b.build().await;
        expose(&h);
        global(&h, "PARENT_PATH", parent_path.to_string_lossy().to_string());
        global(&h, "CWD", other.to_string_lossy().to_string());
        let paths: Vec<String> = eval(
            &h,
            r#"
            S:load(C, PARENT_PATH)
            local manual = S:child(C, {run_id="manual", seq=1, label="manual"})
            manual.close()
            local a = mare.agent.spawn({prompt="go", label="auto", cwd=CWD, no_session=true})
            a:wait()
            local out = {}
            for _, f in ipairs(S:children(C)) do out[#out+1] = f.path end
            return out
        "#,
        )
        .await;
        assert_eq!(paths.len(), 2);
        let dir = parent_path.parent().unwrap();
        assert!(paths.iter().all(|p| std::path::Path::new(p).starts_with(dir.join("agents"))));
        h.shutdown().await;
        drop(h);
        mare_store::delete_session(&parent_path).unwrap();
        assert!(paths.iter().all(|p| !std::path::Path::new(p).exists()));
    })
    .await
}

#[tokio::test]
async fn host_child_writer_precedes_even_a_max_priority_plugin() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("persist-probe.lua"),
            r#"
            return { name="persist-probe", apply=function(ctx)
              if mare.mode == "child" then
                ctx:on("agent/persist", function(ev)
                  ev.message.probe_intercepted = true
                  return true
                end, {priority=math.maxinteger})
              end
            end }
        "#,
        )
        .unwrap();
        let ephemeral = env.host().faux(json!([{ "text": "done" }])).no_session().build().await;
        expose(&ephemeral);
        global(&ephemeral, "CWD", env.cwd.to_string_lossy().to_string());
        let hit: bool = eval(
            &ephemeral,
            r#"
            local a = mare.agent.spawn({prompt="probe", cwd=CWD, no_session=true})
            local r = a:wait()
            return r.messages[1].probe_intercepted == true
        "#,
        )
        .await;
        assert!(hit, "the probe really installed in the child");
        ephemeral.shutdown().await;
        drop(ephemeral);
        let h = env.host().faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (hit, count): (bool, usize) = eval(
            &h,
            r#"
            local a = mare.agent.spawn({prompt="recorded", cwd=CWD, no_session=true})
            local r = a:wait()
            local files = S:children(C)
            local entries = mare.store.read(files[1].path)
            return r.messages[1].probe_intercepted == true, #entries
        "#,
        )
        .await;
        assert!(!hit, "the host's writer answers before the plugin");
        assert!(count >= 4, "the transcript contains messages");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn same_named_children_finish_in_reverse_order_without_swapping_transcripts() {
    local(async {
        let env = TestEnv::new().await;
        // A file latch crosses the child VM boundary without sharing Lua userdata.
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("child-finish-gate.lua"),
            r#"
            return { name="child-finish-gate", config={gate_dir=false}, apply=function(ctx, cfg)
              if mare.mode ~= "child" or not cfg.gate_dir then return end
              ctx:on("agent/end", function()
                assert(mare.fs.write(cfg.gate_dir .. "/slow-entered", "ready"))
                for _=1,3000 do
                  if mare.fs.read(cfg.gate_dir .. "/slow-release") then
                    assert(mare.fs.write(cfg.gate_dir .. "/slow-released", "observed"))
                    return
                  end
                  mare.task.sleep(10)
                end
                error("slow child was not released by fast child-end")
              end, {timeout_ms=false})
            end }
            "#,
        )
        .unwrap();
        let h = env.host().faux(json!([{ "text": "default" }])).build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let order: String = eval(
            &h,
            r#"
            local names, identities, ended = {}, {}, {}
            C:on("agent/child-start", function(ev)
              identities[ev.id] = ev.child_session_id
              for _, f in ipairs(S:children(C)) do
                local head = mare.store.read(f.path)[1]
                if head.id == ev.child_session_id then names[ev.id] = head.meta.task end
              end
            end)
            C:on("agent/child-end", function(ev)
              assert(ev.child_session_id == identities[ev.id])
              if names[ev.id] == "slow" then
                assert(mare.fs.read(CWD .. "/slow-released"), "slow finished without release")
              end
              ended[#ended+1] = names[ev.id]
              if names[ev.id] == "fast" then
                assert(mare.fs.write(CWD .. "/slow-release", "go"))
              end
            end)
            local a = mare.agent.spawn({prompt="slow", label="same", task="slow", run_id="run", seq=1,
              cwd=CWD, no_session=true, config={plugins={["child-finish-gate"]={gate_dir=CWD},
                ["provider-faux"]={script_json='[{"text":"slow result"}]'}}}})
            -- Observe that slow is held at its real agent/end before starting fast.
            local entered = false
            for _=1,3000 do
              if mare.fs.read(CWD .. "/slow-entered") then entered = true break end
              mare.task.sleep(10)
            end
            assert(entered, "slow child did not enter its completion gate")
            assert(#ended == 0, "slow child completed before release")
            local b = mare.agent.spawn({prompt="fast", label="same", task="fast", run_id="run", seq=2,
              cwd=CWD, no_session=true, config={plugins={["provider-faux"]={script_json='[{"text":"fast result"}]'}}}})
            a:wait() b:wait()
            for _=1,100 do if #ended == 2 then break end mare.task.sleep(10) end
            local results = {}
            for _, f in ipairs(S:children(C)) do
              local entries = mare.store.read(f.path)
              local task = entries[1].meta.task
              for _, e in ipairs(entries) do
                if e.type == "message" and e.message.role == "assistant" then
                  results[task] = e.message.content[1].text
                end
              end
            end
            assert(results.slow == "slow result" and results.fast == "fast result")
            return table.concat(ended, ",")
        "#,
        )
        .await;
        assert_eq!(order, "fast,slow");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn failed_same_named_child_status_survives_session_reload() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done", "delay_ms": 1000 }])).build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let parent_path: String = eval(
            &h,
            r#"
            local a = mare.agent.spawn({prompt="cancel", label="same", task="cancel", run_id="r1", seq=1,
                cwd=CWD, no_session=true})
            local b = mare.agent.spawn({prompt="finish", label="same", task="finish", run_id="r1", seq=2,
                cwd=CWD, no_session=true, config={plugins={["provider-faux"]={script_json='[{"text":"done"}]'}}}})
            a:cancel()
            assert(not pcall(a.wait, a))
            b:wait()
            return S:info(C).path
        "#,
        )
        .await;
        h.shutdown().await;
        drop(h);
        let resumed = env.host().build().await;
        expose(&resumed);
        global(&resumed, "PARENT_PATH", parent_path);
        let states: String = eval(
            &resumed,
            r#"
            S:load(C, PARENT_PATH)
            local ctx = {session={info=function() return S:info(C) end,
                                  children=function() return S:children(C) end}}
            function ctx:on(n, f) C:on(n, f) end
            local members = require("agents.store")(ctx).snapshot().members
            local states = {}
            for _, m in ipairs(members) do states[#states+1] = m.task .. ":" .. m.state end
            table.sort(states)
            return table.concat(states, ",")
        "#,
        )
        .await;
        assert_eq!(states, "cancel:failed,finish:done");
        resumed.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn child_creation_holds_the_parent_lock_until_the_child_exists() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            assert(S:info(C).path == nil)
            local child = S:child(C, {run_id="run", seq=1, label="child"})
            local old = S:info(C).path
            assert(old and mare.fs.stat(old))
            local ok, err = mare.store.delete(old)
            assert(not ok and err:find("already open")) -- parent's writer holds the lock
            S:new(C)
            ok, err = mare.store.delete(old)
            assert(not ok and err:find("already open")) -- now the child writer holds its lock
            child.close() -- closing an old child is safe after switching sessions
            ok, err = mare.store.delete(old)
            assert(ok, err)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_locked_parent_cannot_gain_a_child_from_its_read_only_view() {
    local(async {
        let env = TestEnv::new().await;
        let parent = env.write_session("locked-parent.jsonl", &[]);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let parent_for_thread = parent.clone();
        let worker = std::thread::spawn(move || {
            let guard = mare_store::lock_session(&parent_for_thread).unwrap();
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(guard);
        });
        locked_rx.recv().unwrap();
        let h = env.host().build().await;
        expose(&h);
        global(&h, "PARENT_PATH", parent.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.ui.connected = function() return true end
            mare.ui.select = function() return 2 end -- view the locked parent read-only
            S:load(C, PARENT_PATH)
            assert(S:info(C).readonly)
            local ok = pcall(S.child, S, C, {run_id="run", seq=1, label="child"})
            assert(not ok and #S:children(C) == 0)
        "#,
        )
        .await;
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn duplicate_child_session_identity_never_selects_a_transcript() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done", "delay_ms": 1000 }])).build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            local ctx = {session={info=function() return S:info(C) end,
                                  children=function() return S:children(C) end}}
            function ctx:on(n, f) C:on(n, f) end
            local store = require("agents.store")(ctx)
            local copied = false
            C:on("agent/child-start", function(ev)
              for _, f in ipairs(S:children(C)) do
                local head = mare.store.read(f.path)[1]
                if head.id == ev.child_session_id then
                  local path = f.path:gsub("[^/\\]+$", "999-duplicate.jsonl")
                  local fake = mare.store.open(path, {auxiliary=true})
                  fake:append(head, {sync=true})
                  fake:append({type="state", state="closed"}, {sync=true})
                  fake:close()
                  copied = true
                  break
                end
              end
            end)
            local a = mare.agent.spawn({prompt="go", label="same", run_id="run", seq=1,
                cwd=CWD, no_session=true})
            for _=1,500 do if copied then break end mare.task.sleep(10) end
            assert(copied)
            local snap = store.snapshot()
            assert(#snap.members == 3)
            for _, m in ipairs(snap.members) do assert(m.unassociated) end
            a:cancel()
            pcall(a.wait, a)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn real_agent_tool_can_spawn_with_saved_and_ephemeral_parent_sessions() {
    for ephemeral in [false, true] {
        local(async {
            let env = TestEnv::new().await;
            let script = json!([
                { "tool_calls": [{ "name": "delegate_probe", "arguments": {} }] },
                { "text": "parent done" }
            ]);
            let mut builder = env.host().faux(script);
            if ephemeral {
                builder = builder.no_session();
            }
            let h = builder.build().await;
            expose(&h);
            global(&h, "CWD", env.cwd.to_string_lossy().to_string());
            assert!(eval::<bool>(&h, "return S:info(C).path == nil").await);
            exec(
                &h,
                r#"
                TOOL_ACTIVE, TOOL_PATH, TOOL_DONE, START_PATH = false, nil, nil, nil
                C:on("agent/tool-start", function(ev)
                  if ev.call.name == "delegate_probe" then START_PATH = S:info(C).path end
                end)
                T:register(C, "delegate_probe", {description="delegate", side_effect="read", idempotent=true,
                  parameters={type="object", properties={}}, execute=function()
                    TOOL_ACTIVE = mare.exec.current() ~= nil
                    TOOL_PATH = S:info(C).path
                    local a = mare.agent.spawn({prompt="child", label="same", cwd=CWD, no_session=true,
                      config={plugins={["provider-faux"]={script_json='[{"text":"child done"}]'}}}})
                    TOOL_DONE = a:wait().text
                    return TOOL_DONE
                  end})
            "#,
            )
            .await;
            let result = h.prompt("delegate", json!({})).await.unwrap();
            assert!(result.get("error").is_none_or(serde_json::Value::is_null), "{result}");
            let (active, path, start_path, done, children): (bool, Option<String>, Option<String>, String, usize) =
                eval(&h, "return TOOL_ACTIVE, TOOL_PATH, START_PATH, TOOL_DONE, #S:children(C)").await;
            assert!(active, "spawn ran inside a real tool execution context");
            assert_eq!(done, "child done");
            if ephemeral {
                assert!(path.is_none() && start_path.is_none());
                assert_eq!(children, 0, "an ephemeral parent creates no transcript");
            } else {
                let path = path.expect("user message saved the parent before tool execution");
                assert_eq!(start_path.as_deref(), Some(path.as_str()));
                assert_eq!(children, 1, "the host recorded the child");
                let entries = mare_store::read_entries(std::path::Path::new(&path)).unwrap();
                assert!(entries.iter().any(|e| e["type"] == "message" && e["message"]["role"] == "user"));
                assert!(
                    entries
                        .iter()
                        .any(|e| e["type"] == "tool_state" && e["name"] == "delegate_probe" && e["state"] == "started")
                );
            }
            h.shutdown().await;
        })
        .await
    }
}

#[tokio::test]
async fn real_agent_tool_spawn_in_read_only_parent_does_not_create_a_transcript() {
    local(async {
        let env = TestEnv::new().await;
        let parent = env.write_session("readonly-parent.jsonl", &[]);
        let original = std::fs::read(&parent).unwrap();
        let guard = mare_store::lock_session(&parent).unwrap();
        let h = env
            .host()
            .faux(json!([
                { "tool_calls": [{ "name": "delegate_probe", "arguments": {} }] },
                { "text": "parent done" }
            ]))
            .build()
            .await;
        expose(&h);
        global(&h, "PARENT_PATH", parent.to_string_lossy().to_string());
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.ui.connected = function() return true end
            mare.ui.select = function() return 2 end
            S:load(C, PARENT_PATH)
            assert(S:info(C).readonly)
            TOOL_ACTIVE, TOOL_DONE = false, nil
            T:register(C, "delegate_probe", {description="delegate", side_effect="read", idempotent=true,
              parameters={type="object", properties={}}, execute=function()
                TOOL_ACTIVE = mare.exec.current() ~= nil
                local a = mare.agent.spawn({prompt="child", label="same", cwd=CWD, no_session=true,
                  config={plugins={["provider-faux"]={script_json='[{"text":"child done"}]'}}}})
                TOOL_DONE = a:wait().text
                return TOOL_DONE
              end})
        "#,
        )
        .await;
        let result = h.prompt("delegate", json!({})).await.unwrap();
        assert!(result.get("error").is_none_or(serde_json::Value::is_null), "{result}");
        let (active, done, children): (bool, String, usize) =
            eval(&h, "return TOOL_ACTIVE, TOOL_DONE, #S:children(C)").await;
        assert!(active);
        assert_eq!(done, "child done");
        assert_eq!(children, 0);
        assert_eq!(std::fs::read(&parent).unwrap(), original);
        h.shutdown().await;
        drop(guard);
    })
    .await
}

#[tokio::test]
async fn direct_tool_without_saved_parent_rejects_recorded_spawn_without_creating_files() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (result, children, path): (String, usize, Option<String>) = eval(
            &h,
            r#"
            T:register(C, "direct_probe", {description="delegate", side_effect="read", idempotent=true,
              parameters={type="object", properties={}}, execute=function()
                assert(mare.exec.current() ~= nil)
                local ok, err = pcall(mare.agent.spawn, {prompt="child", cwd=CWD, no_session=true})
                return ok and "unexpected success" or tostring(err)
              end})
            local r = T:execute(nil, {id="direct", name="direct_probe", arguments={}}, {on_state=function() return true end})
            local text = type(r.content) == "string" and r.content or r.content[1].text
            return text, #S:children(C), S:info(C).path
        "#,
        )
        .await;
        assert!(result.contains("parent session must be saved"), "{result}");
        assert_eq!(children, 0);
        assert!(path.is_none());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn child_transcript_input_error_is_not_accepted_by_the_ephemeral_recorder() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("bad-record.lua"),
            r#"
          return {name="bad-record", apply=function(ctx)
            if mare.mode == "child" then
              ctx:on("agent/start", function()
                local attempts = 0
                local ev = setmetatable({}, {__index=function(_, k)
                  if k == "message" then
                    attempts = attempts + 1
                    if attempts == 1 then error("injected message lookup failure") end
                    return {role="user", content={{type="text", text="fallback would accept"}}}
                  end
                end})
                local r = ctx:bail("agent/persist", ev)
                ctx:emit("probe/record", {accepted = r == true,
                  error = type(r) == "table" and r.error or ""})
              end)
            end
          end}
        "#,
        )
        .unwrap();
        let h = env.host().faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (accepted, error): (bool, String) = eval(
            &h,
            r#"
            local a = mare.agent.spawn({prompt="go", cwd=CWD, no_session=true})
            local seen
            while true do
              local ev = a:next_event()
              if not ev then break end
              if ev.name == "probe/record" then seen = ev.payload break end
            end
            a:wait()
            return seen.accepted, seen.error
        "#,
        )
        .await;
        assert!(!accepted, "the in-memory recorder must not mask a failed host writer");
        assert!(error.contains("injected message lookup failure"), "{error}");
        h.shutdown().await;
    })
    .await
}

/// The writer is swapped to the kernel's /dev/full only in an isolated test process. The child
/// is held at a real approval while its transcript fd is changed, so its next message hits ENOSPC.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn child_transcript_disk_failure_after_tool_start_is_reported_without_claiming_an_ack() {
    const CHILD: &str = "MARE_TEST_CHILD_TRANSCRIPT_DISK_FAILURE";
    if std::env::var_os(CHILD).is_none() {
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "suite::subagents::child_transcript_disk_failure_after_tool_start_is_reported_without_claiming_an_ack",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .kill_on_drop(true);
        let output = tokio::time::timeout(std::time::Duration::from_secs(40), command.output())
            .await
            .expect("isolated disk-failure test timed out")
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    local(async {
        use std::os::fd::AsRawFd;
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .faux(write_script("fault-side-effect.txt"))
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "permission": "auto" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            ASKED, RELEASE, DONE, DONE_OK, DONE_ERROR = false, false, false, nil, nil
            C:on("tool/approval", function()
              ASKED = true
              while not RELEASE do mare.task.sleep(10) end
              return {decision="allow", grant="allow"}
            end)
            local a = mare.agent.spawn({prompt="write", label="writer", cwd=CWD,
              no_session=true, permission="read-only"})
            mare.task.spawn(function()
              DONE_OK, DONE_ERROR = pcall(a.wait, a)
              DONE = true
            end)
        "#,
        )
        .await;
        wait_until(20, "child approval", || async { eval::<bool>(&h, "return ASKED").await }).await;
        let path: String = eval(&h, "return S:children(C)[1].path").await;
        let path = std::path::PathBuf::from(path);
        let transcript_fd = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .find_map(|entry| {
                let fd: i32 = entry.file_name().to_string_lossy().parse().ok()?;
                let target = std::fs::read_link(entry.path()).ok()?;
                if target != path {
                    return None;
                }
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                (flags >= 0 && flags & libc::O_ACCMODE == libc::O_RDWR).then_some(fd)
            })
            .expect("open child transcript fd");
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        // SAFETY: this is a dedicated subprocess, the child is paused before its next write,
        // and transcript_fd is the open descriptor owned by that child's SessionFile.
        assert_eq!(unsafe { libc::dup2(full.as_raw_fd(), transcript_fd) }, transcript_fd);
        exec(&h, "RELEASE = true").await;
        wait_until(20, "child to report transcript failure", || async { eval::<bool>(&h, "return DONE").await }).await;
        let (ok, error): (bool, String) = eval(&h, "return DONE_OK, tostring(DONE_ERROR)").await;
        assert!(!ok && error.contains("child transcript persistence failed"), "{error}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("fault-side-effect.txt")).unwrap(), "hi");
        let entries = mare_store::read_entries(&path).unwrap();
        assert!(entries.iter().any(|e| e["type"] == "message" && e["message"]["role"] == "assistant"));
        assert!(!entries.iter().any(|e| e["type"] == "tool_state"));
        assert!(!entries.iter().any(|e| e["type"] == "state" && e["state"] == "closed"));
        h.shutdown().await;
    })
    .await
}

/// Kill a real host while a child tool has performed a side effect but not returned. The
/// transcript is intentionally only a conversation record: no started/ack or recovery claim.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn killed_child_host_leaves_no_false_tool_recovery_evidence() {
    const CONTROL: &str = "MARE_TEST_CHILD_CRASH_CONTROL";
    if let Some(control) = std::env::var_os(CONTROL) {
        local(async {
            let control = std::path::PathBuf::from(control);
            let home = control.join("home");
            let cwd = control.join("work");
            std::fs::create_dir_all(home.join("config/plugins")).unwrap();
            std::fs::create_dir_all(&cwd).unwrap();
            std::fs::write(
                home.join("config/plugins/crash-probe.lua"),
                r#"
              return {name="crash-probe", inject={"tools"}, apply=function(ctx)
                if mare.mode == "child" then
                  ctx.tools:register("crash_probe", {description="crash probe", side_effect="write",
                    idempotent=false, parameters={type="object", properties={}}, execute=function()
                      assert(mare.fs.write(mare.cwd .. "/side-effect", "written"))
                      while true do mare.task.sleep(1000) end
                    end})
                end
              end}
            "#,
            )
            .unwrap();
            // This process is exclusively the crash fixture.
            unsafe { std::env::set_var("MARE_HOME", &home) };
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let h = mare_host::Host::new(mare_host::HostOptions {
                cwd: cwd.clone(),
                mode: mare_shared::ui::Mode::Print,
                config: json!({"model":"faux/echo", "plugins": {
                    "permissions":{"enabled":false},
                    "provider-faux":{"script_json":json!([{"tool_calls":[{"name":"crash_probe", "arguments":{}}]}]).to_string()}
                }}),
                load_init: false,
                project_trusted: true,
                args: json!({"permission":"full-access"}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            expose(&h);
            global(&h, "CWD", cwd.to_string_lossy().to_string());
            exec(
                &h,
                r#"CH = mare.agent.spawn({prompt="perform side effect", cwd=CWD,
                no_session=true, permission="full-access"})"#,
            )
            .await;
            let path: String = eval(&h, "return S:children(C)[1].path").await;
            std::fs::write(control.join("transcript-path"), path).unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(40)).await;
            panic!("crash fixture should have been killed");
        })
        .await;
        return;
    }
    let control = tempfile::tempdir().unwrap();
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "suite::subagents::killed_child_host_leaves_no_false_tool_recovery_evidence", "--nocapture"])
        .env(CONTROL, control.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("crash fixture exited early: {status}");
            }
            if control.path().join("transcript-path").exists() && control.path().join("work/side-effect").exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("child did not reach its side effect");
    child.kill().await.unwrap();
    let path = std::fs::read_to_string(control.path().join("transcript-path")).unwrap();
    let entries = mare_store::read_entries(std::path::Path::new(&path)).unwrap();
    assert_eq!(std::fs::read_to_string(control.path().join("work/side-effect")).unwrap(), "written");
    assert!(entries.iter().any(|e| e["type"] == "message"
        && e["message"]["role"] == "assistant"
        && e["message"]["content"].as_array().is_some_and(|c| c.iter().any(|b| b["name"] == "crash_probe"))));
    assert!(!entries.iter().any(|e| e["type"] == "tool_state"));
    assert!(
        !entries
            .iter()
            .any(|e| e["type"] == "custom" && e["kind"].as_str().is_some_and(|k| k.starts_with("agent/request")))
    );
    assert!(!entries.iter().any(|e| e["type"] == "state" && e["state"] == "closed"));
    let _file = mare_store::SessionFile::open_existing(std::path::Path::new(&path), None).unwrap();
}

#[tokio::test]
async fn cancelling_child_clears_its_pending_parent_approval() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", touch_script("cancelled-child.txt")).await;
        let result: String = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            eval(
                &h,
                r#"
            local asked, result = false, nil
            C:on("tool/approval", function()
                asked = true
                mare.task.sleep(60000)
                return { decision = "allow", grant = "allow_session" }
            end, { timeout_ms = false })
            C:on("tool/approval-result", function(ev) result = ev end)
            local child = mare.agent.spawn({ prompt = "touch", cwd = CWD, no_session = true })
            while not asked do mare.task.sleep(5) end
            child:cancel()
            pcall(child.wait, child)
            while not result do mare.task.sleep(5) end
            return result.decision .. ":" .. result.source
        "#,
            ),
        )
        .await
        .expect("the cancelled approval remained pending");
        assert_eq!(result, "deny:cancelled");
        assert!(!env.cwd.join("cancelled-child.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn core_agent_admission_and_shutdown_cover_unawaited_children() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([{ "text": "done", "delay_ms": 60000 }]))
            .config(json!({"agents":{"max_active":1,"max_depth":1}}))
            .build()
            .await;
        let rejected: bool = eval(
            &h,
            r#"
            CHILD = mare.agent.spawn({prompt="wait", no_session=true})
            local ok, err = pcall(mare.agent.spawn, {prompt="over capacity", no_session=true})
            return not ok and tostring(err):find("agent_capacity_limit", 1, true) ~= nil
        "#,
        )
        .await;
        assert!(rejected);
        tokio::time::timeout(std::time::Duration::from_secs(10), h.shutdown()).await.unwrap();
        let closed: bool = eval(
            &h,
            r#"
            local ok, err = pcall(mare.agent.spawn, {prompt="after close", no_session=true})
            return not ok and tostring(err):find("agent_tree_closed", 1, true) ~= nil
        "#,
        )
        .await;
        assert!(closed);
    })
    .await;
}

#[tokio::test]
async fn shutdown_drains_real_grandchildren_and_child_config_cannot_raise_depth() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("tree-probe.lua"),
            r#"
          return {name="tree-probe", apply=function(ctx)
            if mare.mode ~= "child" then return end
            local depth = mare.config.probe_depth or 1
            ctx:on("agent/start", function()
              local ok, err = pcall(mare.agent.spawn, {prompt="descendant", no_session=true,
                config={probe_depth=depth+1, agents={max_active=999,max_depth=999}}})
              if not ok then
                assert(tostring(err):find("agent_depth_limit",1,true))
                assert(mare.fs.write(mare.cwd .. "/depth-rejected", "yes"))
              end
            end)
            ctx:on("app/shutdown", function()
              assert(mare.fs.write(mare.cwd .. "/closed-" .. depth, "yes"))
            end)
          end}
        "#,
        )
        .unwrap();
        let h = env
            .host()
            .faux(json!([{ "text": "done", "delay_ms": 60000 }]))
            .config(json!({"agents":{"max_active":4,"max_depth":2}}))
            .build()
            .await;
        exec(&h, "CHILD = mare.agent.spawn({prompt='root child',no_session=true})").await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !env.cwd.join("depth-rejected").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), h.shutdown()).await.unwrap();
        assert!(env.cwd.join("closed-1").exists());
        assert!(env.cwd.join("closed-2").exists());
    })
    .await;
}

#[tokio::test]
async fn cancelling_first_real_child_wait_preserves_later_and_repeated_results() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "child completed", "delay_ms": 200 }])).no_session().build().await;
        let (text, repeated, cancelled): (String, String, bool) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            eval(
                &h,
                r#"
            local child = mare.agent.spawn({prompt="finish after waiter cancellation", no_session=true})
            local entered = false
            local closed_context
            local first = mare.exec.run({tool="wait-probe"}, function()
                return mare.task.spawn(function()
                    local closing <close> = setmetatable({}, {__close=function()
                        closed_context = (mare.exec.current() or {}).tool
                    end})
                    entered = true
                    return child:wait()
                end)
            end)
            while not entered do mare.task.sleep(1) end
            -- The task runs through child:wait() to its first suspension before this resumes.
            first:abort()
            local first_ok, first_err = pcall(first.wait, first)
            assert(closed_context == "wait-probe", "cancelled waiter closes under its inherited tool context")
            local result = child:wait()
            local again = child:wait()
            return result.text, again.text, not first_ok and tostring(first_err):find("cancel",1,true) ~= nil
            "#,
            ),
        )
        .await
        .expect("a cancelled first waiter must not block later waits");
        assert!(cancelled, "the original waiter was cancelled while the child remained live");
        assert_eq!(text, "child completed");
        assert_eq!(repeated, text);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn model_subagent_tool_wait_round_trip() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": { "prompt": "child work", "name": "worker-1", "wait": true } }] },
            { "text": "parent done" }
        ]);
        let h = env
            .host()
            .faux(script)
            .config(json!({ "agents": { "max_depth": 1 } }))
            .no_session()
            .build()
            .await;
        let res = h.prompt("delegate", json!({})).await.unwrap();
        assert_eq!(res["text"], "parent done");
        let summary: String = eval(
            &h,
            r#"
            local items = mare.agent.list()
            assert(#items == 1, "expected 1 spawned subagent, got " .. #items)
            return items[1].name .. ":" .. items[1].status
            "#,
        )
        .await;
        assert_eq!(summary, "worker-1:completed");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn model_subagent_tool_list_steer_and_cancel() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "subagent_list", "arguments": {} }] },
            { "tool_calls": [{ "name": "subagent_steer", "arguments": { "id": "slow-worker", "text": "please wrap up" } }] },
            { "tool_calls": [{ "name": "subagent_cancel", "arguments": { "id": "slow-worker" } }] },
            { "tool_calls": [{ "name": "subagent_wait", "arguments": { "id": "slow-worker" } }] },
            { "text": "controlled" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        exec(
            &h,
            r#"
            SLOW = mare.agent.spawn({
                prompt = "slow child",
                name = "slow-worker",
                no_session = true,
                config = { plugins = { ["provider-faux"] = { script_json = '[{"text":"slow done","delay_ms":60000}]' } } }
            })
            "#,
        )
        .await;
        let res = h.prompt("control subagent", json!({})).await.unwrap();
        assert_eq!(res["text"], "controlled");
        let status: String = eval(&h, "return mare.agent.wait('slow-worker').status").await;
        assert_eq!(status, "cancelled");
        h.shutdown().await;
    })
    .await;
}
