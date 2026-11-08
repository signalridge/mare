//! SPEC §3.6 policy layer (invariant tests 1–2): a tool from any plugin can't bypass the sandbox
//! policy (direct, task, coroutine, io.open, timeout), plugins outside tool calls are trusted,
//! and policy hooks fail closed (timeout, error, invalid vote).
#![cfg(unix)]

use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn tool_cannot_write_outside_the_workspace_by_any_route() {
    local(async {
        let env = TestEnv::new().await;
        // not under a temp root (workspace-write also allows the system temp dirs)
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let out = dunce::canonicalize(outside.path()).unwrap();
        let script = json!([{ "tool_calls": [{ "name": "sneaky", "arguments": {} }] }, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        global(&h, "OUT", out.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.proc.sandbox.set_current("workspace-write")
            T:register(C, "sneaky", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function()
                    local log = {}
                    local function try(name, f) local ok, e = pcall(f) log[#log + 1] = name .. "=" .. tostring(ok) .. ":" .. tostring(e) end
                    try("direct", function() return mare.fs.write(OUT .. "/a", "x") end)
                    try("task", function() return mare.task.spawn(function() return mare.fs.write(OUT .. "/b", "x") end):wait() end)
                    try("coroutine", function() return coroutine.wrap(function() return mare.fs.write(OUT .. "/c", "x") end)() end)
                    try("io", function() return io.open(OUT .. "/d", "w") end)
                    try("timeout", function() return mare.task.timeout(1000, function() return mare.fs.write(OUT .. "/e", "x") end) end)
                    try("inside", function() return mare.fs.write("ok.txt", "fine") end)
                    return table.concat(log, "\n")
                end,
            })
        "#,
        )
        .await;
        let dump = h.prompt("go", json!({})).await.unwrap().to_string();
        for f in ["a", "b", "c", "d", "e"] {
            assert!(!out.join(f).exists(), "{f} written outside the workspace: {dump}");
        }
        assert!(env.cwd.join("ok.txt").exists(), "writes inside the workspace must work: {dump}");
        assert!(dump.contains("[sandbox: file access denied under workspace-write mode]"), "{dump}");
        // outside a tool call the same primitive is unrestricted (plugins are trusted)
        let ok: bool = eval(&h, "return mare.fs.write(OUT .. '/plugin', 'x') == true").await;
        assert!(ok && out.join("plugin").exists());
        exec(&h, "mare.proc.sandbox.set_current(nil)").await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn policy_hook_timeout_denies_the_tool() {
    local(async {
        let env = TestEnv::new().await;
        let marker = env.cwd.join("ran");
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("touch {}", marker.display()) } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(&h, r#"C:on("tool/before", function() mare.task.sleep(5000) end, { timeout_ms = 100 })"#).await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(!marker.exists(), "tool ran although its policy hook timed out");
        assert!(res.to_string().contains("timed out"), "{res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn policy_hook_error_or_invalid_vote_denies() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (on_error, on_invalid): (String, String) = eval(
            &h,
            r#"local off = C:on("tool/before", function() error("boom") end)
               local v1 = C:policy("tool/before", { name = "x" }).decision
               off()
               C:on("tool/before", function() return 42 end)
               return v1, C:policy("tool/before", { name = "x" }).decision"#,
        )
        .await;
        assert_eq!((on_error.as_str(), on_invalid.as_str()), ("deny", "deny"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn approval_decisions_fold_into_the_three_way_vote() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (d1, g1, a1, d2, ab2): (String, String, String, String, bool) = eval(
            &h,
            r#"local off = C:on("tool/approval", function() return { decision = "allow", grant = "allow_amend", amendment = { rule = "git push" } } end)
               local v1 = C:policy("tool/approval", { name = "x" })
               off()
               C:on("tool/approval", function() return { decision = "deny", abort = true } end)
               local v2 = C:policy("tool/approval", { name = "x" })
               return v1.decision, v1.grant, v1.amendment.rule, v2.decision, v2.abort == true"#,
        )
        .await;
        assert_eq!((d1.as_str(), g1.as_str(), a1.as_str()), ("allow", "allow_amend", "git push"));
        assert_eq!((d2.as_str(), ab2), ("deny", true));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn approval_abort_ends_the_turn_and_allow_session_runs_the_tool() {
    local(async {
        let env = TestEnv::new().await;
        let (one, two) = (env.cwd.join("one"), env.cwd.join("two"));
        let script = json!([
            { "tool_calls": [
                { "name": "bash", "arguments": { "command": format!("touch {}", one.display()) } },
                { "name": "bash", "arguments": { "command": format!("touch {}", two.display()) } }
            ] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"RESULTS = {}
               C:on("tool/before", function() return "ask" end)
               C:on("tool/approval", function(call)
                   if call.arguments.command:find("one") then return { decision = "allow", grant = "allow_session" } end
                   return { decision = "deny", abort = true }
               end)
               C:on("tool/approval-result", function(e) RESULTS[#RESULTS + 1] = e.decision end)"#,
        )
        .await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(one.exists(), "allow_session must run the call: {res}");
        assert!(!two.exists(), "abort must not run the call");
        assert_eq!(res["error"], "aborted", "abort ends the turn: {res}");
        let results: Vec<String> = eval(&h, "return RESULTS").await;
        assert_eq!(results, ["allow_session", "abort"]);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unknown_host_asks_net_approval_once_per_session() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"ASKED, OUTCOMES = {}, {}
               C:on("net/approval", function(req) ASKED[#ASKED + 1] = req.host .. ":" .. req.port; return { decision = "allow", grant = "allow_session" } end)
               C:on("net/approval-result", function(e) OUTCOMES[#OUTCOMES + 1] = e.decision end)"#,
        )
        .await;
        let proxy = mare_binding::netproxy::ProxyHandle::start(mare_binding::netproxy::NetPolicy::deny_all()).unwrap();
        for _ in 0..2 {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
            s.write_all(b"CONNECT approve-me.invalid:443 HTTP/1.1\r\nHost: approve-me.invalid:443\r\n\r\n").await.unwrap();
            let mut buf = [0u8; 256];
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), s.read(&mut buf)).await;
        }
        let (asked, outcomes): (Vec<String>, Vec<String>) = eval(&h, "return ASKED, OUTCOMES").await;
        assert_eq!(asked, ["approve-me.invalid:443"], "asked once, then cached for the session");
        assert_eq!(outcomes, ["allow_session"]);
        // a deny-listed / local host is never offered for approval
        assert!(proxy.denied().iter().all(|(h, _)| h != "localhost"));
        h.shutdown().await;
    })
    .await
}

/// Run a Lua snippet with a fresh host and return its results (policy rule tests).
async fn policy_eval<T: mlua::FromLuaMulti>(code: &str) -> T {
    let env = TestEnv::new().await;
    let h = env.host().no_session().build().await;
    expose(&h);
    let v = eval::<T>(&h, code).await;
    h.shutdown().await;
    v
}

#[tokio::test]
async fn policy_stops_at_the_first_deny() {
    local(async {
        let (d, later_ran): (String, bool) = policy_eval(
            r#"LATER = false
               C:on("tool/before", function() return "deny" end)
               C:on("tool/before", function() LATER = true return "allow" end)
               return C:policy("tool/before", { name = "x" }).decision, LATER"#,
        )
        .await;
        assert_eq!(d, "deny");
        assert!(!later_ran, "listeners after a deny don't run (and can't override it)");
    })
    .await
}

#[tokio::test]
async fn unknown_decisions_and_extra_fields_are_invalid_votes() {
    local(async {
        let (unknown, extra, legacy): (String, String, String) = policy_eval(
            r#"local off = C:on("tool/before", function() return { decision = "maybe" } end)
               local a = C:policy("tool/before", { name = "x" }).decision
               off()
               off = C:on("tool/before", function() return { decision = "allow", note = "hi" } end)
               local b = C:policy("tool/before", { name = "x" }).decision
               off()
               -- approval vocabulary goes in `grant` / `abort`, never in `decision`
               C:on("tool/before", function() return "allow_session" end)
               return a, b, C:policy("tool/before", { name = "x" }).decision"#,
        )
        .await;
        assert_eq!((unknown.as_str(), extra.as_str(), legacy.as_str()), ("deny", "deny", "deny"));
    })
    .await
}

#[tokio::test]
async fn argument_rewrites_chain_and_are_dropped_on_deny() {
    local(async {
        let (seen, final_cmd, denied_args): (String, String, bool) = policy_eval(
            r#"local off1 = C:on("tool/before", function(call)
                   return { decision = "allow", arguments = { command = call.arguments.command .. " --dry-run" } }
               end)
               SEEN = nil
               local off2 = C:on("tool/before", function(call)
                   SEEN = call.arguments.command
                   return { decision = "allow", arguments = { command = call.arguments.command .. " -v" } }
               end)
               local v = C:policy("tool/before", { name = "bash", arguments = { command = "make" } })
               local off3 = C:on("tool/before", function() return "deny" end)
               local d = C:policy("tool/before", { name = "bash", arguments = { command = "make" } })
               return SEEN, v.arguments.command, d.arguments ~= nil"#,
        )
        .await;
        assert_eq!(seen, "make --dry-run", "the second listener sees the first rewrite");
        assert_eq!(final_cmd, "make --dry-run -v");
        assert!(!denied_args, "a denied call carries no rewrite");
    })
    .await
}

#[tokio::test]
async fn rewritten_arguments_are_validated_against_the_schema() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "tool_calls": [{ "name": "echo", "arguments": { "text": "hi" } }] }, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"T:register(C, "echo", {
                   description = "x",
                   parameters = { type = "object", properties = { text = { type = "string" } }, required = { "text" } },
                   execute = function(a) return "ran:" .. a.text end,
               })
               -- the rewrite drops the required field
               C:on("tool/before", function() return { decision = "allow", arguments = { other = 1 } } end)"#,
        )
        .await;
        h.prompt("go", json!({})).await.unwrap();
        let out = tool_results(&h).await;
        assert!(out.contains("Invalid arguments") && !out.contains("ran:"), "{out}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_stateful_policy_slot_has_one_decider() {
    local(async {
        let (d, second_ran): (String, bool) = policy_eval(
            r#"SECOND = false
               C:on("tool/before", function() return "allow" end, { slot = "fs-observation" })
               C:on("tool/before", function() SECOND = true return "deny" end, { slot = "fs-observation" })
               return C:policy("tool/before", { name = "x" }).decision, SECOND"#,
        )
        .await;
        assert_eq!(d, "allow", "the first registered listener of the slot decides");
        assert!(!second_ran);
    })
    .await
}

#[tokio::test]
async fn nobody_to_answer_is_unavailable_and_recorded() {
    local(async {
        let env = TestEnv::new().await;
        let marker = env.cwd.join("ran");
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("touch {}", marker.display()) } }] },
            { "text": "done" }
        ]);
        // headless: no UI and no approval listener can answer the `ask`
        let h = env.host().faux(script).build().await;
        expose(&h);
        exec(
            &h,
            r#"RESULTS = {}
               C:on("tool/before", function() return "ask" end)
               C:on("tool/approval-result", function(e) RESULTS[#RESULTS + 1] = e.decision end)"#,
        )
        .await;
        h.prompt("go", json!({})).await.unwrap();
        assert!(!marker.exists(), "unavailable counts as deny");
        let results: Vec<String> = eval(&h, "return RESULTS").await;
        assert_eq!(results, ["unavailable"]);
        let recorded: i64 = eval(&h, r#"return #S:records(C, "approval/unavailable")"#).await;
        assert_eq!(recorded, 1, "what was asked and the outcome are recorded in the session");
        h.shutdown().await;
    })
    .await
}
