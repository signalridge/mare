use crate::common::*;

/// Codex tui_keymap.rs:814 tests that a shortcut can be customized or disabled.
#[tokio::test]
async fn agents_open_key_can_be_disabled_by_empty_string_or_false() {
    local(async {
        for (name, key, expected) in [
            ("empty", Some(serde_json::json!("")), None),
            ("false", Some(serde_json::json!(false)), None),
            ("custom", Some(serde_json::json!("<F8>")), Some("f8")),
            ("default", None, Some("left")),
        ] {
            let env = TestEnv::new().await;
            let mut config = serde_json::json!({ "plugins": { "agents": { "keys": {} } } });
            if let Some(key) = key {
                config["plugins"]["agents"]["keys"]["open"] = key;
            }
            let h = env.host().builtins(&["agents"]).no_session().config(config).build().await;
            let (active, keys): (bool, Vec<String>) = eval(
                &h,
                r#"local keys = {}
                   for _, binding in ipairs(mare.keymap.list()) do
                       if binding.action == "agents" and binding.context == "editor" then
                           keys[#keys + 1] = binding.key
                       end
                   end
                   return mare.plugins.status("agents").active == true, keys"#,
            )
            .await;
            assert!(active, "agents must start with the {name} key configuration");
            assert_eq!(keys, expected.into_iter().map(str::to_owned).collect::<Vec<_>>(), "{name}");
            h.shutdown().await;
        }
    })
    .await;
}

#[tokio::test]
async fn provider_empty_oauth_key_is_rejected_without_affecting_valid_providers() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins/oauth-key-probe");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("init.lua"),
            r#"return {
              name = "oauth-key-probe", inject = { "llm" },
              providers = { "empty-oauth", "valid-oauth", "without-oauth" },
              apply = function(ctx)
                ctx.llm:register_provider({ provider = "empty-oauth", oauth_key = "" })
                ctx.llm:register_provider({ provider = "valid-oauth", oauth_key = "valid-oauth-key" })
                ctx.llm:register_provider({ provider = "without-oauth" })
              end,
            }"#,
        )
        .unwrap();

        let h = env.host().user_plugins().no_session().build().await;
        global(&h, "LLM", h.service_table("llm").unwrap());
        let (bad_absent, valid_key, no_oauth, status): (bool, String, bool, String) = eval(
            &h,
            r#"local valid = LLM:provider("valid-oauth")
               local without = LLM:provider("without-oauth")
               return LLM:provider("empty-oauth") == nil,
                   valid and valid.oauth_key or "missing",
                   without ~= nil and without.oauth_key == nil,
                   mare.json.encode(mare.plugins.status("oauth-key-probe"))"#,
        )
        .await;
        h.shutdown().await;

        let status: serde_json::Value = serde_json::from_str(&status).unwrap();
        let problems = status["problems"].as_array().unwrap();
        assert!(bad_absent, "provider with empty oauth_key must not register: {status}");
        assert_eq!(valid_key, "valid-oauth-key");
        assert!(no_oauth, "providers without OAuth remain valid");
        assert!(
            problems.iter().any(|problem| {
                problem["key"] == "provider:empty-oauth"
                    && problem["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("oauth_key") && message.contains("non-empty"))
            }),
            "missing actionable oauth_key declaration problem: {status}"
        );
    })
    .await;
}

#[tokio::test]
async fn third_party_tool_uses_the_guarded_entry_and_persistent_agent_contract() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins/contract-probe");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("init.lua"),
            r#"return { name = "contract-probe", inject = { "tools", "policy" }, apply = function(ctx)
                 ctx.tools:register("contract_write", {
                   description = "write a contract probe file", side_effect = "write",
                   parameters = { type = "object", properties = { path = { type = "string" } }, required = { "path" } },
                   execute = function(a) assert(mare.fs.write(a.path, "plugin result")) return "written" end,
                 })
                 ctx.policy:voter("tool/before", function(call)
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
        let path: String = eval(&h, "return S:info().path").await;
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
                 require("mare_lib").service(ctx, "review", { run = function() return require("review.run").go() end, viewer = function() end })
               end }"#,
        )
        .unwrap();
        std::fs::write(pdir.join("lua/review/run.lua"), r#"return { go = function() return "v1" end }"#).unwrap();
        let h = env.host().builtins(&["review"]).user_plugins().build().await;
        global(&h, "R", h.kernel.service("review").unwrap());
        assert_eq!(eval::<String>(&h, "return R:run()").await, "v1");
        // a different mtime even on coarse filesystems
        let f = pdir.join("lua/review/run.lua");
        std::fs::write(&f, r#"return { go = function() return "v2!" end }"#).unwrap();
        let t = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(t).unwrap();
        h.kernel.reload(Some("review")).await.unwrap();
        global(&h, "R", h.kernel.service("review").unwrap());
        assert_eq!(eval::<String>(&h, "return R:run()").await, "v2!");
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

const COUNTER: &str = r#"return { name = "rel", provide = { "rel" }, contracts = { rel = { required = { "v" } } }, apply = function(ctx)
    mare._applies = (mare._applies or 0) + 1
    require("mare_lib").service(ctx, "rel", { v = function() return "v1" end })
  end }"#;

#[tokio::test]
async fn required_modules_run_in_their_plugin_environment() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins/envp");
        std::fs::create_dir_all(pdir.join("lua/envp")).unwrap();
        std::fs::write(
            pdir.join("init.lua"),
            r#"return { name = "envp", provide = { "envp" }, contracts = { envp = { required = { "get" } } }, apply = function(ctx)
                 PLUGIN_ONLY = "yes" -- a top-level global write is refused (SPEC §3.2.1)
                 require("mare_lib").service(ctx, "envp", { get = function() return require("envp.m").get() end })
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
        assert_eq!(eval::<Option<String>>(&h, "return E:get()").await.as_deref(), Some("yes"));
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
        assert!(crate::common::plugin_active(&h.kernel, "rel"));
        global(&h, "S", h.kernel.service("rel").unwrap());
        assert_eq!(eval::<String>(&h, "return S:v()").await, "v1");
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
        write_bumped(&f, r#"return { name = "rel", provide = { "rel" }, contracts = { rel = { required = { "v" } } }, apply = function() error("boom") end }"#, 2);
        let applied = h.kernel.reload(Some("rel")).await.unwrap();
        assert_eq!(applied, vec!["rel".to_string()]);
        // the old definition came back as a fresh instance (applied a second time)
        assert_eq!(eval::<i64>(&h, "return mare._applies").await, 2);
        global(&h, "S", h.kernel.service("rel").unwrap());
        assert_eq!(eval::<String>(&h, "return S:v()").await, "v1");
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
        write_bumped(&f, r#"return { name = "rel", provide = { "rel" }, contracts = { rel = { required = { "v" } } }, apply = function() error("boom") end }"#, 2);
        let out = h.reload_all().await.unwrap();
        assert!(out["notices"].to_string().contains("boom"), "{out}");
        assert!(crate::common::plugin_active(&h.kernel, "rel"), "never left unloaded");
        global(&h, "S", h.kernel.service("rel").unwrap());
        assert_eq!(eval::<String>(&h, "return S:v()").await, "v1");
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
        exec(&h, r#"mare._errors = 0; C.cordis:on("kernel/error", function() mare._errors = mare._errors + 1 end)"#)
            .await;
        for _ in 0..3 {
            h.kernel.emit("probe/ping", mlua::MultiValue::new()).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(eval::<(i64, i64)>(&h, "return mare._pings, mare._errors").await, (3, 3), "every time");
        assert!(crate::common::plugin_active(&h.kernel, "flaky"), "the plugin is not disabled");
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
          ctx:effect(function() return function() mare._dispose_started=true; for _ = 1, 12000 do if mare._dispose_release then break end mare.task.sleep(5) end; mare._dispose_done=true end end)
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
