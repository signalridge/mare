//! Sub-agents (`mare.agent.spawn`) and permissions (SPEC §5.9 part six): a child inherits the
//! parent's preset as its ceiling and may only be stricter; its approval requests bubble up to the
//! parent's approval path, labelled with their origin, and are honoured; headless with nobody to
//! answer denies.
#![cfg(unix)]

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
    let mut b = env
        .host()
        .faux(script)
        .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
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
/// child's tool result. Esc on the reason prompt leaves the plain "declined by the user".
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
        assert!(messages.contains("declined by the user: use the scratch dir"), "{messages}");
        assert!(!env.cwd.join("w.txt").exists());
        // skipping the reason (Esc / empty): the plain decline
        let messages: String = eval(
            &h,
            r#"mare.ui.input = function() return nil end
               local a = mare.agent.spawn({ prompt = "write w", permission = "read-only", cwd = CWD, no_session = true })
               return mare.json.encode(a:wait().messages)"#,
        )
        .await;
        assert!(messages.contains("declined by the user") && !messages.contains("declined by the user:"), "{messages}");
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

/// "Always allow" in a sub-agent's approval writes the rule to the shared table exactly as the
/// main agent's does (SPEC §5.9 part six; Codex `core/src/exec_policy.rs:437-484`: the parent
/// appends the amendment): the parent writes it, rebuilt from the approved call, and the parent,
/// a second child and the rules file all have it — the second child isn't asked.
#[tokio::test]
async fn a_child_always_allow_is_shared_with_the_parent_and_other_children() {
    local(async {
        let env = TestEnv::new().await;
        let touch = json!({ "tool_calls": [{ "name": "bash", "arguments": { "command": "touch made.txt",
            "sandbox_permissions": "all", "justification": "make the file" } }] });
        let h = parent(&env, "auto", json!([touch, { "text": "done" }])).await;
        let (dialogs, parent_vote): (usize, String) = eval(
            &h,
            r#"local n = 0
               mare.ui.connected = function() return true end
               mare.ui.select = function() n = n + 1 return nil, nil, "A" end -- remember
               SPAWN({ prompt = "touch", label = "one", permission = "read-only" })
               SPAWN({ prompt = "touch", label = "two", permission = "read-only" })
               local v = P:check(nil, { name = "bash", arguments = { command = "touch made.txt",
                   sandbox_permissions = "all", justification = "x" } }, { side_effect = "external" })
               return n, v.decision"#,
        )
        .await;
        assert_eq!(dialogs, 1, "the second child used the shared rule");
        assert_eq!(parent_vote, "allow", "the parent sees the child's rule");
        let file = env.home.path().join("state/permissions.json");
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let rules = doc["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 1, "written once, by the parent: {doc}");
        assert_eq!(rules[0]["argv"], json!(["touch", "made.txt"]));
        assert_eq!(rules[0]["scope"], "all");
        assert!(rules[0]["deny_args"].as_array().is_some_and(|a| !a.is_empty()), "the parent's deny_args: {doc}");
        assert!(env.cwd.join("made.txt").exists());
        h.shutdown().await;
    })
    .await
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
