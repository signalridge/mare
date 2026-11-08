//! User plugins through the host: a two-layer plugin (`init.lua` + `lua/` modules) reloads its
//! modules (Neovim runtimepath style).

use crate::common::*;

#[tokio::test]
async fn reload_picks_up_edited_lua_modules() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins/review");
        std::fs::create_dir_all(pdir.join("lua/review")).unwrap();
        std::fs::write(
            pdir.join("init.lua"),
            r#"return { name = "review", provide = { "review" }, apply = function(ctx)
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
            r#"PLUGIN_ONLY = "yes"
               return { name = "envp", provide = { "envp" }, apply = function(ctx)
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
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake"}}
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
        let cfg = serde_json::json!({ "plugins": { "mcp": { "servers": { "fake": { "command": "python3", "args": [server.to_string_lossy()] } } } } });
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
