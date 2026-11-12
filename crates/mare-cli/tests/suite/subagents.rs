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

/// Two children ask for the same call; the first answer saves a rule. When the queued request's
/// turn comes the parent evaluates it like a fresh call: covered by the new rule it runs without
/// a dialog; a deny rule that arrived meanwhile refuses it (not Kimi's "same action, approve the
/// rest", `approval/controller.ts:14-25`).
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
            let second = if deny { "rule:deny" } else { "rule:allow" };
            assert_eq!(results, format!("user:allow_amend {second}"));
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
/// Without a trusted binding, neither approval may be assigned to a transcript by label.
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
                  assert(m.live_id == origin.id and m.seq == nil and m.unassociated)
                  seen[#seen+1] = origin.task .. ":unassociated"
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
        assert_eq!(seen, "one:unassociated,two:unassociated");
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
            C:emit("agent/child-start", {id=20, label="one", run_id="r1", seq=1})
            C:emit("agent/child-end", {id=20, ok=false})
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
