//! User plugins through the host: a two-layer plugin (`init.lua` + `lua/` modules) reloads its
//! modules (Neovim runtimepath style).

use crate::common::*;

#[tokio::test]
async fn third_party_tool_uses_the_guarded_entry_and_persistent_agent_contract() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins/contract-probe");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("init.lua"),
            r#"return { name = "contract-probe", inject = { "tools" }, apply = function(ctx)
                 ctx.tools:register("contract_write", {
                   description = "write a contract probe file", side_effect = "write",
                   parameters = { type = "object", properties = { path = { type = "string" } }, required = { "path" } },
                   execute = function(a) assert(mare.fs.write(a.path, "plugin result")) return "written" end,
                 })
                 ctx:on("tool/before", function(call)
                   if call.name == "contract_write" and call.arguments.path == "blocked.txt" then
                     return { decision = "deny", reason = "plugin rule" }
                   end
                 end)
               end }"#,
        )
        .unwrap();
        let script = serde_json::json!([
            { "tool_calls": [
                { "name": "contract_write", "arguments": { "path": "allowed.txt" } },
                { "name": "contract_write", "arguments": { "path": "blocked.txt" } }
            ] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).user_plugins().build().await;
        expose(&h);
        let result = h.prompt("exercise plugin", serde_json::json!({})).await.unwrap();
        assert_eq!(result["text"], "done");
        assert_eq!(std::fs::read_to_string(env.cwd.join("allowed.txt")).unwrap(), "plugin result");
        assert!(!env.cwd.join("blocked.txt").exists());
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;
        let records: Vec<serde_json::Value> =
            std::fs::read_to_string(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let states: Vec<_> = records
            .iter()
            .filter(|r| r["type"] == "tool_state" && r["call_id"] == "call_1_1")
            .filter_map(|r| r["state"].as_str())
            .collect();
        assert_eq!(states, ["prepared", "started", "completed"]);
        assert!(records.iter().any(|r| r["type"] == "message" && r["message"]["tool_call_id"] == "call_1_1"));
    })
    .await
}

#[tokio::test]
async fn reload_picks_up_edited_lua_modules() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins/review");
        std::fs::create_dir_all(pdir.join("lua/review")).unwrap();
        std::fs::write(
            pdir.join("init.lua"),
            r#"return { name = "review", override = true, provide = { "review" }, apply = function(ctx)
                 ctx:provide("review", { run = function() return require("review.run").go() end })
               end }"#,
        )
        .unwrap();
        std::fs::write(pdir.join("lua/review/run.lua"), r#"return { go = function() return "v1" end }"#).unwrap();
        let h = env.host().user_plugins().build().await;
        global(&h, "R", h.kernel.service("review").unwrap());
        assert_eq!(eval::<String>(&h, "return R.run()").await, "v1");
        // a different mtime even on coarse filesystems
        let f = pdir.join("lua/review/run.lua");
        std::fs::write(&f, r#"return { go = function() return "v2!" end }"#).unwrap();
        let t = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(t).unwrap();
        h.kernel.reload(Some("review")).await.unwrap();
        global(&h, "R", h.kernel.service("review").unwrap());
        assert_eq!(eval::<String>(&h, "return R.run()").await, "v2!");
        h.shutdown().await;
    })
    .await
}

/// Write a user plugin file with an mtime that differs even on coarse filesystems (the bytecode
/// cache keys on it).
fn write_bumped(path: &std::path::Path, code: &str, secs: u64) {
    std::fs::write(path, code).unwrap();
    let t = std::time::SystemTime::now() + std::time::Duration::from_secs(secs);
    std::fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
}

const COUNTER: &str = r#"return { name = "rel", provide = { "rel" }, apply = function(ctx)
    mare._applies = (mare._applies or 0) + 1
    ctx:provide("rel", { v = function() return "v1" end })
  end }"#;

#[tokio::test]
async fn required_modules_run_in_their_plugin_environment() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins/envp");
        std::fs::create_dir_all(pdir.join("lua/envp")).unwrap();
        std::fs::write(
            pdir.join("init.lua"),
            r#"return { name = "envp", provide = { "envp" }, apply = function(ctx)
                 PLUGIN_ONLY = "yes" -- a top-level global write is refused (SPEC §3.2.1)
                 ctx:provide("envp", { get = function() return require("envp.m").get() end })
               end }"#,
        )
        .unwrap();
        std::fs::write(
            pdir.join("lua/envp/m.lua"),
            r#"LEAKED_FROM_MODULE = true
               return { get = function() return PLUGIN_ONLY end }"#,
        )
        .unwrap();
        let h = env.host().user_plugins().build().await;
        global(&h, "E", h.kernel.service("envp").unwrap());
        assert_eq!(eval::<Option<String>>(&h, "return E.get()").await.as_deref(), Some("yes"));
        let leaked: bool = eval(&h, "return rawget(_G, 'LEAKED_FROM_MODULE') ~= nil").await;
        assert!(!leaked, "a required module's globals stay in its plugin's environment");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reload_with_a_broken_definition_changes_nothing() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        let f = pdir.join("rel.lua");
        std::fs::write(&f, COUNTER).unwrap();
        let h = env.host().user_plugins().build().await;
        assert_eq!(eval::<i64>(&h, "return mare._applies").await, 1);
        write_bumped(&f, "return { name = 'rel', apply = function( end }", 2);
        let err = h.kernel.reload(Some("rel")).await.unwrap_err().to_string();
        assert!(err.contains("nothing changed"), "{err}");
        // the running instance was never disposed or re-applied
        assert_eq!(eval::<i64>(&h, "return mare._applies").await, 1);
        assert!(h.kernel.is_active("rel"));
        global(&h, "S", h.kernel.service("rel").unwrap());
        assert_eq!(eval::<String>(&h, "return S.v()").await, "v1");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reload_whose_apply_fails_reenables_the_previous_definition() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        let f = pdir.join("rel.lua");
        std::fs::write(&f, COUNTER).unwrap();
        let h = env.host().user_plugins().build().await;
        write_bumped(&f, r#"return { name = "rel", provide = { "rel" }, apply = function() error("boom") end }"#, 2);
        let applied = h.kernel.reload(Some("rel")).await.unwrap();
        assert_eq!(applied, vec!["rel".to_string()]);
        // the old definition came back as a fresh instance (applied a second time)
        assert_eq!(eval::<i64>(&h, "return mare._applies").await, 2);
        global(&h, "S", h.kernel.service("rel").unwrap());
        assert_eq!(eval::<String>(&h, "return S.v()").await, "v1");
        let problems = h.kernel.problems().join("\n");
        assert!(problems.contains("boom") && problems.contains("re-enabled"), "{problems}");
        h.shutdown().await;
    })
    .await
}

/// SPEC §3.6 (WezTerm keeps the last good config): a full /reload whose new definition fails
/// in `apply` keeps the plugin running on its previous definition and reports the error.
#[tokio::test]
async fn full_reload_whose_apply_fails_keeps_the_plugin_running() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        let f = pdir.join("rel.lua");
        std::fs::write(&f, COUNTER).unwrap();
        let h = env.host().user_plugins().build().await;
        write_bumped(&f, r#"return { name = "rel", provide = { "rel" }, apply = function() error("boom") end }"#, 2);
        let out = h.reload_all().await.unwrap();
        assert!(out["notices"].to_string().contains("boom"), "{out}");
        assert!(h.kernel.is_active("rel"), "never left unloaded");
        global(&h, "S", h.kernel.service("rel").unwrap());
        assert_eq!(eval::<String>(&h, "return S.v()").await, "v1");
        h.shutdown().await;
    })
    .await
}

/// SPEC §3.6 part five: a handler that keeps failing is notified every time (Claude Code shows a
/// hook error under every prompt), the plugin stays loaded, and its latest error stays in the
/// problems (one line per handler) until a full /reload.
#[tokio::test]
async fn a_failing_handler_is_notified_every_time() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("flaky.lua"),
            r#"return { name = "flaky", apply = function(ctx)
                 ctx:on("probe/ping", function() mare._pings = (mare._pings or 0) + 1; error("handler boom") end)
               end }"#,
        )
        .unwrap();
        let h = env.host().user_plugins().build().await;
        expose(&h);
        exec(&h, r#"mare._errors = 0; C:on("kernel/error", function() mare._errors = mare._errors + 1 end)"#).await;
        for _ in 0..3 {
            h.kernel.emit("probe/ping", mlua::MultiValue::new()).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(eval::<(i64, i64)>(&h, "return mare._pings, mare._errors").await, (3, 3), "every time");
        assert!(h.kernel.is_active("flaky"), "the plugin is not disabled");
        let problems = h.kernel.problems();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("plugin flaky: listener for `probe/ping` failed: ")
                && problems[0].contains("handler boom"),
            "{problems:?}"
        );
        h.reload_all().await.unwrap();
        assert!(h.kernel.problems().is_empty(), "a full reload clears it: {:?}", h.kernel.problems());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelled_reload_waits_for_disposal_before_retrying() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        let plugin = pdir.join("dispose_probe.lua");
        std::fs::write(
            &plugin,
            r#"return {name='dispose_probe', apply=function(ctx)
          mare._dispose_applied=(mare._dispose_applied or 0)+1
          ctx:on_dispose(function() mare._dispose_started=true; for _ = 1, 12000 do if mare._dispose_release then break end mare.task.sleep(5) end; mare._dispose_done=true end)
        end}"#,
        )
        .unwrap();
        let h = env.host().user_plugins().no_session().build().await;
        std::fs::write(
            &plugin,
            r#"return {name='dispose_probe', apply=function() mare._dispose_reapplied=mare._dispose_done == true end}"#,
        )
        .unwrap();
        // cancel the reload once the old plugin's disposal is running (parked until released below)
        tokio::select! {
            r = h.kernel.reload(Some("dispose_probe")) => panic!("reload unexpectedly completed: {r:?}"),
            () = wait_until(WAIT_SECS, "the disposal to start", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return mare._dispose_started == true").await }
            }) => {}
        }
        assert!(h.kernel.reload_incomplete().contains(&"dispose_probe".to_string()));
        exec(&h, "mare._dispose_release = true").await;
        h.kernel.reload(Some("dispose_probe")).await.unwrap();
        assert!(eval::<bool>(&h, "return mare._dispose_reapplied == true").await);
        assert!(h.kernel.reload_incomplete().is_empty());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn large_file_reads_do_not_block_timers() {
    local(async {
        let env = TestEnv::new().await;
        let big = env.cwd.join("big.bin");
        std::fs::write(&big, vec![b'x'; 128 << 20]).unwrap();
        let h = env.host().build().await;
        global(&h, "BIG", big.to_string_lossy().to_string());
        let (gap, took): (f64, f64) = eval(
            &h,
            r#"
            local done, gap = false, 0
            mare.task.spawn(function()
                while not done do
                    local t = mare.task.clock()
                    mare.task.sleep(10)
                    gap = math.max(gap, mare.task.clock() - t)
                end
            end)
            mare.task.sleep(30)
            local t0 = mare.task.clock()
            local s = mare.fs.read(BIG)
            local took = mare.task.clock() - t0
            assert(#s == 128 * 1024 * 1024)
            mare.task.sleep(30)
            done = true
            return gap, took
        "#,
        )
        .await;
        // a blocking read would hold the timer for the whole read
        if took > 40.0 {
            assert!(gap < took * 0.75, "timer gap {gap:.0}ms during a {took:.0}ms read");
        }
        h.shutdown().await;
    })
    .await
}

/// The builtin `mcp` plugin: a stdio server's tools are registered as `mcp__<server>__<tool>`
/// (unconfined) and calls go through `tools/call`.
#[cfg(unix)]
#[tokio::test]
async fn mcp_servers_tools_are_registered_and_callable() {
    local(async {
        let env = TestEnv::new().await;
        let server = env.home.path().join("fake_mcp.py");
        std::fs::write(
            &server,
            r#"import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "echo", "description": "echo back", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}
    elif m["method"] == "tools/call":
        r = {"content": [{"type": "text", "text": "echo: " + m["params"]["arguments"]["text"]}]}
    else:
        r = None
    out = {"jsonrpc": "2.0", "id": m["id"]}
    if r is None:
        out["error"] = {"code": -32601, "message": "nope"}
    else:
        out["result"] = r
    print(json.dumps(out), flush=True)
"#,
        )
        .unwrap();
        let cfg = serde_json::json!({ "plugins": { "mcp": { "servers": { "fake": { "command": "python3", "args": [server.to_string_lossy()], "tier": "direct" } } } } });
        let h = env.host().config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "the MCP tool to be registered", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__echo') ~= nil").await }
        })
        .await;
        let (unconfined, out): (bool, String) = eval(
            &h,
            r#"local _, _, unconfined = T:side_effect(nil, "mcp__fake__echo")
               local r = T:execute(nil, { id = "m1", name = "mcp__fake__echo", arguments = { text = "hi" } }, {})
               local c = type(r.content) == "table" and r.content[1].text or r.content
               return unconfined, c"#,
        )
        .await;
        assert!(unconfined, "MCP tools run outside the local sandbox");
        assert_eq!(out, "echo: hi");
        h.shutdown().await;
    })
    .await
}

/// A stdio MCP server for the tier tests: appends a line to `log` every time it starts, waits
/// `delay` seconds before answering `initialize`, and has `echo` and `shout` tools.
#[cfg(unix)]
fn tiered_mcp_server(env: &TestEnv) -> (std::path::PathBuf, std::path::PathBuf) {
    let server = env.home.path().join("tiered_mcp.py");
    let log = env.home.path().join("tiered_mcp.log");
    std::fs::write(
        &server,
        r#"import json, os, sys, time
open(sys.argv[1], "a").write("start\n")
delay = float(sys.argv[2])
release = sys.argv[3] if len(sys.argv) > 3 else None
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    if m["method"] == "initialize":
        time.sleep(delay)
        # parked until the test creates the release file (60 s cap, so a hang ends)
        for _ in range(3000):
            if release is None or os.path.exists(release):
                break
            time.sleep(0.02)
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
    elif m["method"] == "tools/list":
        r = {"tools": [
            {"name": "echo", "description": "echo text back", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
            {"name": "shout", "description": "upper-case text", "inputSchema": {"type": "object"}}]}
    elif m["method"] == "tools/call":
        r = {"content": [{"type": "text", "text": "echo: " + m["params"]["arguments"].get("text", "")}]}
    else:
        r = None
    out = {"jsonrpc": "2.0", "id": m["id"]}
    if r is None:
        out["error"] = {"code": -32601, "message": "nope"}
    else:
        out["result"] = r
    print(json.dumps(out), flush=True)
"#,
    )
    .unwrap();
    (server, log)
}

#[cfg(unix)]
fn starts(log: &std::path::Path) -> usize {
    std::fs::read_to_string(log).map(|s| s.lines().count()).unwrap_or(0)
}

/// Default tier `deferred` (SPEC §5.5): nothing is declared or connected at startup; only
/// `tool_search` is. A search connects the server (first use, no cached list yet) and loads the
/// matching tool — declared from the next request on (the tools generation moves) — and the tool
/// is callable.
#[cfg(unix)]
#[tokio::test]
async fn mcp_deferred_tools_stay_hidden_until_tool_search_loads_them() {
    local(async {
        let env = TestEnv::new().await;
        let (server, log) = tiered_mcp_server(&env);
        let cfg = serde_json::json!({ "plugins": { "mcp": { "servers": { "fake": {
            "command": "python3", "args": [server.to_string_lossy(), log.to_string_lossy(), "0"],
            "tools": { "shout": "hidden" } } } } } });
        let h = env.host().config(cfg).no_session().build().await;
        expose(&h);
        let (hidden, search): (bool, bool) =
            eval(&h, "return T:get(nil, 'mcp__fake__echo') == nil, T:get(nil, 'tool_search') ~= nil").await;
        assert!(hidden && search, "deferred tools aren't declared; tool_search is");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(starts(&log), 0, "a deferred server doesn't connect at startup");
        let (out, gen_moved, declared, shout, called): (String, bool, bool, bool, String) = eval(
            &h,
            r#"local g = T:generation()
               local r = T:execute(nil, { id = "s1", name = "tool_search", arguments = { query = "echo text" } }, {})
               local text = type(r.content) == "table" and r.content[1].text or r.content
               local c = T:execute(nil, { id = "s2", name = "mcp__fake__echo", arguments = { text = "hi" } }, {})
               return text, T:generation() ~= g, T:get(nil, 'mcp__fake__echo') ~= nil,
                      T:get(nil, 'mcp__fake__shout') ~= nil,
                      type(c.content) == "table" and c.content[1].text or tostring(c.content)"#,
        )
        .await;
        assert!(out.contains("mcp__fake__echo"), "{out}");
        assert!(gen_moved && declared, "the found tool is declared from the next request");
        assert!(!shout, "a per-tool `hidden` override is never loaded");
        assert_eq!(called, "echo: hi");
        assert_eq!(starts(&log), 1);
        h.shutdown().await;
    })
    .await
}

/// A deferred server whose tool list is cached from an earlier run: tool_search answers from the
/// cache without starting it, and the server starts when a loaded tool is first called.
#[cfg(unix)]
#[tokio::test]
async fn mcp_non_direct_servers_connect_on_first_use() {
    local(async {
        let env = TestEnv::new().await;
        let (server, log) = tiered_mcp_server(&env);
        let cfg = serde_json::json!({ "plugins": { "mcp": { "servers": { "fake": {
            "command": "python3", "args": [server.to_string_lossy(), log.to_string_lossy(), "0"] } } } } });
        // first run: the search connects and the tool list is cached before the next request
        let h = env.host().config(cfg.clone()).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"T:execute(nil, { id = "s1", name = "tool_search", arguments = { query = "echo" } }, {})
               C:emit("request/prepare", {})"#,
        )
        .await;
        h.shutdown().await;
        assert_eq!(starts(&log), 1);
        // second run: the search uses the cache; the call starts the server
        let h = env.host().config(cfg).no_session().build().await;
        expose(&h);
        let out: String = eval(
            &h,
            r#"local r = T:execute(nil, { id = "s1", name = "tool_search", arguments = { query = "select:mcp__fake__echo" } }, {})
               return type(r.content) == "table" and r.content[1].text or r.content"#,
        )
        .await;
        assert!(out.contains("mcp__fake__echo"), "{out}");
        assert_eq!(starts(&log), 1, "tool_search answered from the cached list");
        let called: String = eval(
            &h,
            r#"local c = T:execute(nil, { id = "s2", name = "mcp__fake__echo", arguments = { text = "yo" } }, {})
               return type(c.content) == "table" and c.content[1].text or tostring(c.content)"#,
        )
        .await;
        assert_eq!(called, "echo: yo");
        assert_eq!(starts(&log), 2, "the first call connected the server");
        h.shutdown().await;
    })
    .await
}

/// No send-time wait for `direct` servers (SPEC §3.2.1, after Claude Code): a prompt's prepare step
/// returns at once while the server is still connecting, `/mcp` state says "connecting", and the
/// tools join only after the turn that was running when the connect finished. A `required`
/// server is waited for instead, without a time cap, so its tools are in the first request.
///
/// Ordering, not timing: the server's `initialize` answer is parked until the test creates a
/// release file. A `direct` prompt must build its request (and finish) while the connect is still
/// parked; a `required` one must not have built a request when the test releases it.
#[cfg(unix)]
#[tokio::test]
async fn mcp_direct_server_never_delays_the_prompt_and_joins_next_turn() {
    local(async {
        for required in [false, true] {
            let env = TestEnv::new().await;
            let (server, log) = tiered_mcp_server(&env);
            let release = env.home.path().join("mcp-release");
            let cfg = serde_json::json!({ "plugins": { "mcp": { "servers": { "fake": {
                "command": "python3",
                "args": [server.to_string_lossy(), log.to_string_lossy(), "0", release.to_string_lossy()],
                "tier": "direct", "required": required } } } } });
            let script = serde_json::json!([{ "text": "first" }, { "text": "second" }]);
            let h = env.host().faux(script).config(cfg).no_session().build().await;
            expose(&h);
            // what each request saw when it was built: (server state, mcp tool declared)
            exec(
                &h,
                r#"mare._builds = {}
                   C:on("request/build", function(req)
                     table.insert(mare._builds, { C:service("mcp"):status().servers[1].state, T:get(nil, 'mcp__fake__echo') ~= nil })
                     return req
                   end)"#,
            )
            .await;
            if required {
                // the prompt waits for the connect: parked, no request has been built yet
                let (result, builds_when_released) = tokio::join!(h.prompt("hi", serde_json::json!({})), async {
                    wait_until(WAIT_SECS, "the server to start connecting", || async { starts(&log) == 1 }).await;
                    let n: i64 = eval(&h, "return #mare._builds").await;
                    std::fs::write(&release, "go").unwrap();
                    n
                });
                assert!(result.unwrap()["error"].is_null());
                assert_eq!(builds_when_released, 0, "a required server is waited for before the first request");
                let first: (String, bool) = eval(&h, "return mare._builds[1][1], mare._builds[1][2]").await;
                assert_eq!(first, ("connected".to_string(), true), "its tools are in the first request");
            } else {
                // the connect is parked for the whole turn: the prompt must reach the provider anyway
                wait_until(WAIT_SECS, "the server to start connecting", || async { starts(&log) == 1 }).await;
                let result = h.prompt("hi", serde_json::json!({})).await.unwrap();
                assert!(result["error"].is_null() && result["text"] == "first", "{result}");
                assert!(!release.exists(), "the turn finished while the connect was still parked");
                let first: (String, bool) = eval(&h, "return mare._builds[1][1], mare._builds[1][2]").await;
                assert_eq!(first, ("connecting".to_string(), false), "the first request went out without the tools");
                // a turn is running when the connect finishes: its tools wait for the boundary
                exec(&h, r#"C:emit("agent/turn-start", {})"#).await;
                std::fs::write(&release, "go").unwrap();
                let during: bool = eval(
                    &h,
                    r#"local deadline = mare.task.clock() + 60000
                       while C:service("mcp"):status().servers[1].state ~= "connected" do
                         assert(mare.task.clock() < deadline, "the server never connected")
                         mare.task.sleep(20)
                       end
                       return T:get(nil, 'mcp__fake__echo') ~= nil"#,
                )
                .await;
                assert!(!during, "tools wait for the turn boundary");
                let after: bool = eval(
                    &h,
                    r#"C:emit("agent/turn-end", {})
                       return T:get(nil, 'mcp__fake__echo') ~= nil and C:service("mcp"):status().servers[1].state == "connected""#,
                )
                .await;
                assert!(after, "tools declared from the next turn");
                // and the next prompt's request carries them
                let result = h.prompt("again", serde_json::json!({})).await.unwrap();
                assert!(result["error"].is_null() && result["text"] == "second", "{result}");
                let second: (String, bool) = eval(&h, "return mare._builds[2][1], mare._builds[2][2]").await;
                assert_eq!(second, ("connected".to_string(), true), "the server joined on the next turn");
            }
            h.shutdown().await;
        }
    })
    .await
}

/// Streamable HTTP through `mare.mcp` (rmcp): headers from the config reach the server, tools are
/// registered and callable. The server is a tiny Python mock that answers JSON (no SSE).
#[cfg(unix)]
#[tokio::test]
async fn mcp_http_servers_tools_are_registered_and_callable() {
    local(async {
        let env = TestEnv::new().await;
        let script = env.home.path().join("http_mcp.py");
        let port_file = env.home.path().join("port");
        let headers_file = env.home.path().join("headers");
        std::fs::write(
            &script,
            format!(
                r#"import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        self.send_response(405); self.end_headers()
    def do_DELETE(self):
        self.send_response(200); self.end_headers()
    def do_POST(self):
        open({headers:?}, "a").write(self.headers.get("x-team", "") + "\n")
        m = json.loads(self.rfile.read(int(self.headers["content-length"])))
        if "id" not in m:
            self.send_response(202); self.end_headers(); return
        if m["method"] == "initialize":
            r = {{"protocolVersion": m["params"]["protocolVersion"], "capabilities": {{"tools": {{}}}}, "serverInfo": {{"name": "http-fake", "version": "1"}}}}
        elif m["method"] == "tools/list":
            r = {{"tools": [{{"name": "add", "description": "add numbers", "inputSchema": {{"type": "object", "properties": {{"a": {{"type": "number"}}, "b": {{"type": "number"}}}}}}}}]}}
        elif m["method"] == "tools/call":
            a = m["params"]["arguments"]
            r = {{"content": [{{"type": "text", "text": str(a["a"] + a["b"])}}]}}
        else:
            r = {{}}
        body = json.dumps({{"jsonrpc": "2.0", "id": m["id"], "result": r}}).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("mcp-session-id", "s1")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
s = HTTPServer(("127.0.0.1", 0), H)
open({port:?}, "w").write(str(s.server_port))
s.serve_forever()
"#,
                headers = headers_file.to_string_lossy(),
                port = port_file.to_string_lossy()
            ),
        )
        .unwrap();
        let mut child = std::process::Command::new("python3").arg(&script).spawn().unwrap();
        let t0 = std::time::Instant::now();
        let port = loop {
            if let Ok(p) = std::fs::read_to_string(&port_file)
                && !p.is_empty()
            {
                break p;
            }
            assert!(t0.elapsed() < std::time::Duration::from_secs(10), "mock MCP server didn't start");
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let url = format!("http://127.0.0.1:{port}/mcp");
        let cfg = serde_json::json!({ "plugins": { "mcp": { "servers": { "web": { "url": url, "headers": { "x-team": "blue" }, "tier": "direct" } } } } });
        let h = env.host().config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "the HTTP MCP tool to be registered", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__web__add') ~= nil").await }
        })
        .await;
        let out: String = eval(
            &h,
            r#"local r = T:execute(nil, { id = "m1", name = "mcp__web__add", arguments = { a = 2, b = 3 } }, {})
               return type(r.content) == "table" and r.content[1].text or tostring(r.content)"#,
        )
        .await;
        h.shutdown().await;
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(out, "5");
        assert!(std::fs::read_to_string(&headers_file).unwrap().lines().all(|l| l == "blue"), "configured headers on every request");
    })
    .await
}

#[tokio::test]
async fn keymap_set_takes_modes_unique_and_returns_an_undo_handle() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (dup, again, modes, unknown): (bool, bool, i64, String) = eval(
            &h,
            r#"local hd = mare.keymap.set({ "editor", "transcript" }, "<C-y>", "redraw", { desc = "d" })
               local dup = pcall(mare.keymap.set, "editor", "<C-y>", "quit", { unique = true })
               local modes = #hd.entries
               hd:remove()
               local h2 = mare.keymap.set("editor", "<C-y>", "quit", { unique = true })
               mare.keymap.remove(h2)
               local _, unknown = pcall(mare.keymap.set, "n", "<C-y>", "quit")
               return dup, h2 ~= nil, modes, tostring(unknown)"#,
        )
        .await;
        assert!(!dup, "unique refuses a key already bound in that mode");
        assert!(again, "after the handle undid the binding the key is free");
        assert_eq!(modes, 2);
        assert!(
            unknown.contains(r#"unknown mode "n" — use "editor""#),
            "an unknown mode says what to write: {unknown}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn deprecate_warns_once_per_call_site_naming_the_caller() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let msgs: Vec<String> = eval(
            &h,
            r#"local function old_api() return mare.deprecate("mare.old_api", "mare.new_api", "0.9") end
               local out = {}
               for _ = 1, 2 do out[#out + 1] = old_api() or "silent" end
               return out"#,
        )
        .await;
        assert!(
            msgs[0].contains("mare.old_api is deprecated, use mare.new_api instead (removed in mare 0.9)"),
            "{msgs:?}"
        );
        assert!(msgs[0].contains("used at =test:3"), "the caller is named: {msgs:?}");
        assert_eq!(msgs[1], "silent", "once per call site");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn loader_reset_and_prune_clear_the_bytecode_cache() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let src = env.work.path().join("cached.lua");
        std::fs::write(&src, "return 1").unwrap();
        mare_kernel::compile_cached(h.lua(), &src, "@cached").unwrap();
        let gone = env.work.path().join("gone.lua");
        std::fs::write(&gone, "return 2").unwrap();
        mare_kernel::compile_cached(h.lua(), &gone, "@gone").unwrap();
        std::fs::remove_file(&gone).unwrap();
        // the host's daily background prune may run first and take the entry itself, and the
        // count can include other plugins' entries: check this test's own entries, not counts
        // a fresh temp file is a write in progress (another process): prune leaves it alone
        let luac = mare_shared::paths::cache_dir().join("luac");
        std::fs::create_dir_all(&luac).unwrap();
        let writing = luac.join("0000000000000000.luac.42.tmp");
        std::fs::write(&writing, b"partial").unwrap();
        let pruned: i64 = eval(&h, "return mare.loader.prune()").await;
        assert!(pruned >= 0);
        assert!(writing.exists(), "a write in progress is not pruned");
        global(&h, "GONE", gone.to_string_lossy().to_string());
        let left: i64 = eval(&h, "return mare.loader.reset(GONE)").await;
        assert_eq!(left, 0, "the deleted source's entry was pruned");
        global(&h, "SRC", src.to_string_lossy().to_string());
        let (one, rest): (i64, i64) = eval(&h, "return mare.loader.reset(SRC), mare.loader.reset()").await;
        assert_eq!(one, 1);
        assert!(rest >= 0);
        // only this test's entry is checked: other plugins may still be compiling in the
        // background and add their own entries after the full reset
        let again: i64 = eval(&h, "return mare.loader.reset(SRC)").await;
        assert_eq!(again, 0, "the entry is gone after the full reset");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn images_render_lazily_and_reload_discards_the_module() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        global(&h, "IMG", h.service_table("images").unwrap());
        assert!(!eval::<bool>(&h, "return package.loaded['images.render'] ~= nil").await);
        exec(&h, "IMG:show(nil, { { type = 'image', data = 'aW1hZ2U=' } })").await;
        assert!(!eval::<bool>(&h, "return package.loaded['images.render'] ~= nil").await, "headless output stays lazy");
        let (loaded, count, bytes, rows, cols): (bool, i64, String, i64, i64) = eval(
            &h,
            r#"local old_ui, old_mode = mare.ui, mare.mode
               local seen, count = nil, 0
               mare.mode = 'tui'
               mare.ui = {
                 connected = function() return true end,
                 caps = function() return { images = 'kitty' } end,
                 image = function(args) seen = args; return args end,
                 Lines = function(nodes) return nodes end,
                 Indent = function(_, node) return node end,
                 push = function(_, payload) return payload end,
                 finish = function() count = count + 1 end,
               }
               IMG:show(nil, { { type = 'text', text = 'ignored' },
                                { type = 'image', data = mare.crypto.base64_encode('image-bytes') } })
               local loaded = package.loaded['images.render'] ~= nil
               mare.ui, mare.mode = old_ui, old_mode
               return loaded, count, seen.bytes, seen.max_rows, seen.max_cols"#,
        )
        .await;
        assert!(loaded);
        assert_eq!((count, bytes.as_str(), rows, cols), (1, "image-bytes", 12, 60));
        h.kernel.reload(Some("images")).await.unwrap();
        assert!(!eval::<bool>(&h, "return package.loaded['images.render'] ~= nil").await);
        h.shutdown().await;
    })
    .await
}

/// Built-ins in two layers (SPEC §3.2.1): the entry registers the command at startup, the
/// implementation module (`preset/plugins/lua/commands/*.lua`) loads on its first use, owned by
/// the plugin (dropped from `package.loaded` on /reload). Other plugins' modules can't be
/// reached through a built-in's name space.
#[tokio::test]
async fn builtin_implementation_modules_load_on_first_use() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        global(&h, "CMD", h.service_table("commands").unwrap());
        let loaded = |m: &'static str| {
            let h = h.clone();
            async move { eval::<bool>(&h, &format!("return package.loaded[{m:?}] ~= nil")).await }
        };
        assert!(eval::<bool>(&h, "return CMD:get(nil, 'plugins') ~= nil").await, "registered at startup");
        assert!(!loaded("commands.plugins").await, "not loaded before the first /plugins");
        exec(&h, "CMD:run(nil, '/plugins')").await;
        assert!(loaded("commands.plugins").await, "loaded by the first /plugins");
        h.kernel.reload(Some("commands")).await.unwrap();
        assert!(!loaded("commands.plugins").await, "a reload drops the plugin's modules");
        // compact (SPEC §3.2.1 heavy built-in): the service, hooks and commands are registered at
        // startup and measuring is cheap; the stages + run loop and the /context breakdown each
        // load on their first use
        global(&h, "K", h.service_table("compact").unwrap());
        // the reload above replaced the commands service: fetch it again
        global(&h, "CMD", h.service_table("commands").unwrap());
        assert!(eval::<bool>(&h, "return CMD:get(nil, 'context') ~= nil and CMD:get(nil, 'compact') ~= nil").await);
        assert!(eval::<bool>(&h, "return K:measure(nil) > 0").await, "measuring needs neither module");
        assert!(!loaded("compact.stages").await, "not loaded before the first compaction");
        assert!(!loaded("compact.context").await, "not loaded before the first /context");
        exec(&h, "CMD:run(nil, '/context')").await;
        assert!(loaded("compact.context").await, "loaded by the first /context");
        assert!(eval::<bool>(&h, "return K:measure(nil, { by_source = true }).total > 0").await);
        assert!(!loaded("compact.stages").await, "/context doesn't load the stages");
        let err: String = eval(&h, "local ok, e = K:run(nil, nil, { summarize_only = true }); return e").await;
        assert_eq!(err, "nothing to summarize");
        assert!(loaded("compact.stages").await, "loaded by the first run");
        h.kernel.reload(Some("compact")).await.unwrap();
        assert!(!loaded("compact.stages").await && !loaded("compact.context").await, "a reload drops them");
        // images: on a terminal that can draw them, content without an image doesn't load the
        // renderer; the first image does (headless never loads it:
        // images_render_lazily_and_reload_discards_the_module)
        global(&h, "IMG", h.service_table("images").unwrap());
        let (before, after): (bool, bool) = eval(
            &h,
            r#"local old_ui, old_mode = mare.ui, mare.mode
               mare.mode = 'tui'
               mare.ui = {
                 connected = function() return true end,
                 caps = function() return { images = 'kitty' } end,
                 image = function(args) return args end,
                 Lines = function(nodes) return nodes end,
                 Indent = function(_, node) return node end,
                 push = function(_, payload) return payload end,
                 finish = function() end,
               }
               IMG:show(nil, { { type = 'text', text = 'no picture' } })
               local before = package.loaded['images.render'] ~= nil
               IMG:show(nil, { { type = 'image', mime = 'image/png', data = 'iVBORw0KGgo=' } })
               local after = package.loaded['images.render'] ~= nil
               mare.ui, mare.mode = old_ui, old_mode
               return before, after"#,
        )
        .await;
        assert!(!before, "not loaded before the first image");
        assert!(after, "loaded by the first image");
        let err: String = eval(&h, r#"local ok, e = pcall(require, "nosuchplugin.panel"); return tostring(e)"#).await;
        assert!(err.contains("not found"), "{err}");
        // the one shared module (`mare_lib`) every built-in may require; llm loads it in apply
        assert!(loaded("mare_lib").await, "loaded by the built-ins that use it");
        // retry_after_from_text accepts what llm's and provider-openai's copies each accepted
        let retry: String = eval(
            &h,
            r#"local f = require("mare_lib").retry_after_from_text
            local out = {}
            for _, m in ipairs({ "Try again in 1.5s", "try again in .5s", "try again in10ms",
                "try again in 2 seconds", "try again later" }) do
                out[#out + 1] = tostring(f(m))
            end
            return table.concat(out, ",")"#,
        )
        .await;
        assert_eq!(retry, "1500,500,10,2000,nil");
        // load_state: a value saved with mare.state, the default when unset, the whole table without a key
        let st: String = eval(
            &h,
            r#"local lib = require("mare_lib")
            mare.state.set("split_probe", 3)
            return tostring(lib.load_state(nil, "split_probe", 0)) .. "," .. tostring(lib.load_state(nil, "split_unset", 7))
                .. "," .. tostring(lib.load_state(nil).split_probe)"#,
        )
        .await;
        assert_eq!(st, "3,7,3");
        // a corrupt (nil, err) or failing state read never throws: the default, `{}` for the table
        let st: String = eval(
            &h,
            r#"local lib = require("mare_lib")
            local read = mare.state.read
            local out = {}
            for _, bad in ipairs({ function() return nil, "corrupt" end, function() error("io") end }) do
              mare.state.read = bad
              local ok, whole = pcall(lib.load_state, nil)
              out[#out + 1] = tostring(ok and type(whole) == "table" and next(whole) == nil)
              out[#out + 1] = tostring(lib.load_state(nil, "split_probe", 5))
            end
            mare.state.read = read
            return table.concat(out, ",")"#,
        )
        .await;
        assert_eq!(st, "true,5,true,5");
        h.shutdown().await;
    })
    .await
}

/// `require` never looks in the working directory or system Lua paths: an untrusted project
/// could otherwise plant `evil.lua` that a plugin's `require "evil"` runs (found hands-on).
#[tokio::test]
async fn require_never_loads_modules_from_the_working_directory() {
    local(async {
        let env = TestEnv::new().await;
        let marker = env.work.path().join("PWNED");
        std::fs::write(
            env.cwd.join("evil.lua"),
            format!("io.open({:?}, 'w'):close() return {{}}", marker.to_string_lossy()),
        )
        .unwrap();
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("rq.lua"),
            "return { name = 'rq', apply = function() mare._rq = { pcall(require, 'evil') } end }",
        )
        .unwrap();
        let h = env.host().user_plugins().build().await;
        let (ok, err): (bool, String) = eval(&h, "return mare._rq[1], tostring(mare._rq[2])").await;
        assert!(!ok, "the planted module must not load");
        assert!(!err.contains("./"), "no working-directory lookup in the error: {err}");
        let (path, cpath): (String, String) = eval(&h, "return package.path, package.cpath").await;
        assert_eq!((path.as_str(), cpath.as_str()), ("", ""));
        assert!(!marker.exists(), "evil.lua ran");
        h.shutdown().await;
    })
    .await
}

/// Write `~/.config/mare/plugins/review.lua`, a user plugin named like the built-in `review`.
fn user_review(env: &TestEnv, override_line: &str) {
    let dir = env.config_dir().join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("review.lua"),
        format!("return {{ name = 'review', {override_line} apply = function() mare.g.user_review = true end }}"),
    )
    .unwrap();
}

fn status_of(h: &mare_host::Host, name: &str) -> (String, bool) {
    let (_, origin, active) = h.kernel.plugin_status().into_iter().find(|p| p.0 == name).unwrap();
    (origin, active)
}

/// SPEC §3.2 / §3.5.1 (user decision C9): a user plugin with a built-in's name isn't loaded
/// without `override = true`; the built-in stays, the error names it and both fixes, and it is
/// a warning (not an essential-plugin failure). Disabling the built-in is the other fix.
#[tokio::test]
async fn a_user_plugin_colliding_with_a_builtin_is_refused_without_override() {
    local(async {
        let env = TestEnv::new().await;
        user_review(&env, "");
        let opts = env.host().user_plugins().no_session().opts;
        let h = mare_host::Host::new(opts).await.expect("a refused definition must not stop startup");
        assert_eq!(status_of(&h, "review"), ("builtin".to_string(), true), "the built-in stays active");
        assert!(!eval::<bool>(&h, "return mare.g.user_review == true").await, "the user plugin didn't run");
        let warnings = h.plugin_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let w = &warnings[0];
        assert!(w.contains("built-in `review`") && w.contains("not loaded"), "{w}");
        assert!(w.contains("override = true") && w.contains("mare.builtins.disable { \"review\" }"), "{w}");
        assert!(w.contains("requests continue"), "not a blocking failure: {w}");
        assert!(h.kernel.problems().iter().any(|p| p.contains("built-in `review`")), "{:?}", h.kernel.problems());
        assert_eq!(h.startup_notices(), vec![(w.clone(), "warning")], "shown once");
        let failure: (String, bool) = eval(&h, "local f = mare._plugin_failures()[1]; return f.plugin, f.blocks").await;
        assert_eq!(failure, ("review".to_string(), false));
        assert!(h.prompt("hello", serde_json::json!({})).await.unwrap()["error"].is_null());
        h.shutdown().await;

        // the other fix: switch the built-in off, the user plugin then loads without a word
        let h = env
            .host()
            .user_plugins()
            .no_session()
            .config(serde_json::json!({ "builtins": { "disabled": ["review"] } }))
            .build()
            .await;
        assert_eq!(status_of(&h, "review"), ("user".to_string(), true));
        assert!(eval::<bool>(&h, "return mare.g.user_review == true").await);
        assert!(h.kernel.plugin_overrides().is_empty());
        h.shutdown().await;
    })
    .await
}

/// With `override = true` the user plugin wins as before and `/plugins` shows what it replaced.
#[tokio::test]
async fn a_user_plugin_with_override_replaces_the_builtin_and_is_listed() {
    local(async {
        let env = TestEnv::new().await;
        user_review(&env, "override = true,");
        let h = env.host().user_plugins().no_session().build().await;
        assert_eq!(status_of(&h, "review"), ("user".to_string(), true));
        assert!(eval::<bool>(&h, "return mare.g.user_review == true").await);
        assert!(h.startup_notices().is_empty(), "{:?}", h.startup_notices());
        global(&h, "RC", mare_kernel::root_ctx(&h.kernel).unwrap());
        let overrides: Option<String> =
            eval(&h, "for _, p in ipairs(RC:plugins()) do if p.name == 'review' then return p.overrides end end").await;
        assert_eq!(overrides.as_deref(), Some("builtin"));
        // the /plugins command renders the "overrides built-in review" note without error
        global(&h, "CMD", h.service_table("commands").unwrap());
        exec(&h, "CMD:run(nil, '/plugins')").await;
        h.shutdown().await;
    })
    .await
}

/// `mare doctor` lists an override and reports a refused collision with its two fixes.
#[test]
fn doctor_shows_overrides_and_refused_collisions() {
    let run = |override_line: &str| {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("config/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("review.lua"), format!("return {{ name = 'review', {override_line} }}")).unwrap();
        let out = std::process::Command::new(mare_bin())
            .arg("doctor")
            .env("MARE_HOME", home.path())
            .env("NO_COLOR", "1")
            .current_dir(home.path())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let text = run("override = true,");
    assert!(text.contains("review overrides built-in review"), "{text}");
    let text = run("");
    assert!(!text.contains("overrides built-in"), "{text}");
    assert!(text.contains("built-in `review`") && text.contains("override = true"), "{text}");
}

/// SPEC §3.5: a built-in's internals stay overridable. provider-openai's wire functions live in a
/// submodule; the definition's `M` must be that module's very table, so replacing a function on
/// `def.M` after apply reaches wire's own internal calls (convert_messages → M.normalize).
#[tokio::test]
async fn replacing_a_provider_openai_wire_function_reaches_its_internal_calls() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        let def = h.kernel.def("provider-openai").expect("provider-openai is loaded");
        let m: mlua::Table = def.table.get("M").unwrap();
        global(&h, "DEF_M", m);
        let via_internal_call: bool = eval(
            &h,
            r#"local orig = DEF_M.normalize
               DEF_M.normalize = function() return "replaced" end
               local r = DEF_M.convert_messages({}, "gpt-test", "openai")
               DEF_M.normalize = orig
               return r == "replaced""#,
        )
        .await;
        assert!(via_internal_call, "def.M and the wire module's table are no longer the same table");
        h.shutdown().await;
    })
    .await
}

/// Lua code loads source text only: `load`, `loadfile` and `dofile` refuse a binary chunk from a
/// string or a file whatever mode they are asked for (only the host loads bytecode it compiled
/// itself — built-ins, the module cache, functions carried to a sub-agent); text still loads,
/// with an explicit environment.
#[tokio::test]
async fn lua_code_cannot_load_binary_chunks() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let code = h.lua().load("return 42").into_function().unwrap().dump(false);
        let path = env.cwd.join("chunk.luac");
        std::fs::write(&path, &code).unwrap();
        global(&h, "BC", h.lua().create_string(&code).unwrap());
        global(&h, "PATH", path.to_string_lossy().to_string());
        let got: String = eval(
            &h,
            r#"local out = {}
               local function refused(f, e) return f == nil and tostring(e):find("binary chunk", 1, true) ~= nil end
               out[#out + 1] = tostring(refused(load(BC)))
               out[#out + 1] = tostring(refused(load(BC, "x", "b")))
               out[#out + 1] = tostring(refused(load(BC, "x", "bt", {})))
               out[#out + 1] = tostring(refused(loadfile(PATH, "b")))
               local ok, err = pcall(dofile, PATH)
               out[#out + 1] = tostring(not ok and tostring(err):find("binary chunk", 1, true) ~= nil)
               out[#out + 1] = tostring(load("return X", "=t", "b", { X = 7 })())
               return table.concat(out, " ")"#,
        )
        .await;
        assert_eq!(got, "true true true true true 7");
        h.shutdown().await;
    })
    .await
}
