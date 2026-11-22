//! The server process: crash and reconnect, environment, stderr and cancellation.

use super::*;

#[tokio::test]
async fn disconnected_client_does_not_restart_inside_deny_read_tool() {
    local(async {
        let env = TestEnv::new().await;
        let secret = env.cwd.join("secret");
        std::fs::write(&secret, "secret").unwrap();
        let fake = Fake::new(&env, "deny-reconnect");
        let spec =
            with(fake.entry(json!({"tools": ["echo", "crash"], "rich": true})), json!({"name": "deny-reconnect"}));
        let h = env.host().builtins(&["mcp"]).no_session().build().await;
        global(&h, "SPEC", mare_shared::lua::json_to_lua(h.lua(), &spec).unwrap());
        global(&h, "SECRET", secret.to_string_lossy().to_string());
        exec(&h, "CL = mare.mcp.connect(SPEC)").await;
        let live: bool = eval(
            &h,
            r#"return mare.exec.run({sandbox = {level = "read-only", network = true,
            deny_read = {SECRET}, accept_partial = {"fs_deny_read"}}}, function()
            return pcall(function() CL:call("echo", {text = "live"}) end)
        end)"#,
        )
        .await;
        assert!(live, "an already connected external IPC client should remain usable");
        exec(&h, "pcall(function() CL:call('crash', {}) end)").await;
        wait_until(10, "MCP server disconnect", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return CL:status() == 'disconnected'").await }
        })
        .await;
        let failures: String = eval(
            &h,
            r#"return mare.exec.run({sandbox = {level = "read-only", network = true,
            deny_read = {SECRET}, accept_partial = {"fs_deny_read"}}}, function()
            local bad = {}
            local probes = {
                refresh = function() return CL:refresh() end,
                call = function() return CL:call("echo", {text = "x"}) end,
                resource = function() return CL:read_resource("test://one") end,
                prompt = function() return CL:get_prompt("greet", {}) end,
            }
            for name, f in pairs(probes) do
                local ok, e = pcall(f)
                if ok or not tostring(e):find("deny_read", 1, true) then bad[#bad + 1] = name end
            end
            return table.concat(bad, ",")
        end)"#,
        )
        .await;
        assert_eq!(failures, "");
        assert_eq!(fake.count("start"), 1, "tool methods must not reopen the client");
        let recovered: bool =
            eval(&h, "CL:reconnect(); return pcall(function() CL:call('echo', {text = 'back'}) end)").await;
        assert!(recovered);
        assert_eq!(fake.count("start"), 2);
        h.shutdown().await;
    })
    .await
}

/// A stdio server that exits is restarted on the next call.
#[tokio::test]
async fn mcp_reconnects_after_a_stdio_server_crash() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "crash");
        let cfg = servers(
            json!({ "fake": with(fake.entry(json!({ "tools": ["echo", "crash"] })), json!({ "tier": "direct" })) }),
        );
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "the tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__crash') ~= nil").await }
        })
        .await;
        let version: i64 = eval(&h, "return T:get('mcp__fake__echo')._version").await;
        let (crashed, refused): (bool, bool) = eval(
            &h,
            r#"local r = T:execute({ id = "c1", name = "mcp__fake__crash", arguments = {} }, {})
               local e = T:execute({ id = "c2", name = "mcp__fake__echo", arguments = { text = "back" } }, {})
               return r.is_error == true, e.is_error == true"#,
        )
        .await;
        assert!(crashed && refused, "the old declaration must not survive reconnect");
        wait_until(15, "the refreshed definition", || {
            let h = h.clone();
            async move { eval::<i64>(&h, "return T:get('mcp__fake__echo')._version").await != version }
        })
        .await;
        let after: String = eval(
            &h,
            r#"local e = T:execute({ id = "c3", name = "mcp__fake__echo", arguments = { text = "back" } }, {})
            return type(e.content) == "table" and e.content[1].text or tostring(e.content)"#,
        )
        .await;
        assert_eq!(after, "echo: back");
        assert_eq!(fake.count("start"), 2, "restarted once");
        h.shutdown().await;
    })
    .await
}

/// stdio servers get the scrubbed environment with env_include / env_exclude applied, `env`
/// numbers and booleans converted, and `${VAR}` / `${env:VAR}` / `${VAR:-default}` expanded;
/// a missing variable is listed. A table value is an error, not silently dropped.
#[tokio::test]
async fn mcp_environment_policy_expansion_and_values() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MCPT_KEEP", "k");
        env.set_var("MCPT_DROP", "d");
        env.set_var("MCPT_API_KEY", "secret");
        env.set_var("MCPT_VAL", "v1");
        let fake = Fake::new(&env, "env");
        let dump = env.home.path().join("env.json");
        let dotenv = env.home.path().join("vars.env");
        std::fs::write(&dotenv, "export FROM_FILE=\"file value\"\nOVERRIDDEN=file # comment\n").unwrap();
        let entry = with(
            fake.entry(json!({ "env_dump": dump })),
            json!({
                "tier": "direct",
                "env_exclude": ["MCPT_DROP"],
                "env_include": ["MCPT_API_KEY"],
                "env_file": dotenv,
                "env": { "NUM": 42, "FLAG": true, "A": "${MCPT_VAL}", "B": "${env:MCPT_VAL}", "C": "${MCPT_NOPE:-dflt}",
                         "D": "${MCPT_MISSING}", "OVERRIDDEN": "env" },
            }),
        );
        let h = env.host().builtins(&["mcp"]).config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the env dump", || {
            let d = dump.clone();
            async move { std::fs::read_to_string(&d).is_ok_and(|s| s.ends_with('}')) }
        })
        .await;
        let got: Value = serde_json::from_str(&std::fs::read_to_string(&dump).unwrap()).unwrap();
        assert_eq!(got["MCPT_KEEP"], "k");
        assert!(got.get("MCPT_DROP").is_none(), "env_exclude");
        assert_eq!(got["MCPT_API_KEY"], "secret", "env_include keeps a credential-shaped name");
        assert_eq!((got["NUM"].as_str(), got["FLAG"].as_str()), (Some("42"), Some("true")));
        assert_eq!((got["A"].as_str(), got["B"].as_str(), got["C"].as_str()), (Some("v1"), Some("v1"), Some("dflt")));
        assert_eq!((got["FROM_FILE"].as_str(), got["OVERRIDDEN"].as_str()), (Some("file value"), Some("env")));
        let out: String = eval(
            &h,
            r#"local req = { action = "list", lines = {}, code = 0 }
               C.cordis:get("bus"):emit("mcp/cli", req) return table.concat(req.lines, "\n")"#,
        )
        .await;
        assert!(out.contains("missing variables: MCPT_MISSING"), "{out}");
        // a table is a configuration error
        global(
            &h,
            "SPEC",
            mare_shared::lua::json_to_lua(
                h.lua(),
                &with(fake.entry(json!({})), json!({ "env": { "BAD": { "x": 1 } } })),
            )
            .unwrap(),
        );
        let err: String = eval(&h, "local ok, e = pcall(mare.mcp.connect, SPEC); return tostring(e)").await;
        assert!(err.contains("env.BAD"), "{err}");
        h.shutdown().await;
    })
    .await
}

/// stderr lines land in the client's tail and in `<state>/mcp.log`; a timed-out call sends
/// `notifications/cancelled`, and so does a call abandoned by its task.
#[tokio::test]
async fn mcp_stderr_is_captured_and_cancellation_is_sent() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "cancel");
        let spec = with(
            fake.entry(json!({ "tools": ["echo", "slow"], "stderr": ["booting fake", "token=abc123secretvalue"] })),
            json!({ "name": "fake" }),
        );
        let h = env.host().builtins(&["mcp"]).no_session().build().await;
        expose(&h);
        global(&h, "SPEC", mare_shared::lua::json_to_lua(h.lua(), &spec).unwrap());
        exec(&h, "CL = mare.mcp.connect(SPEC)").await;
        wait_until(WAIT_SECS, "stderr", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #CL:stderr() >= 2").await }
        })
        .await;
        let tail: Vec<String> = eval(&h, "return CL:stderr()").await;
        assert_eq!(tail[0], "booting fake");
        assert!(!tail[1].contains("abc123secretvalue"), "redacted: {tail:?}");
        let log = std::fs::read_to_string(env.home.path().join("state/mcp.log")).unwrap();
        assert!(log.contains("[fake] stderr: booting fake") && !log.contains("abc123secretvalue"), "{log}");

        let err: String =
            eval(&h, "local ok, e = pcall(CL.call, CL, 'slow', {}, { timeout_ms = 300 }); return tostring(e)").await;
        assert!(err.contains("timed out after 300ms"), "{err}");
        wait_until(WAIT_SECS, "the cancellation after the timeout", || {
            let f = fake.lines();
            async move { f.iter().filter(|l| l.starts_with("notify notifications/cancelled")).count() == 1 }
        })
        .await;
        // abandoned: the task running the call is aborted
        exec(&h, r#"CALL_TASK = mare.task.spawn(function() CL:call('slow', {}, { timeout_ms = 600000 }) end)"#).await;
        // abort only once the server has the request: an abort before it is sent cancels nothing
        wait_until(WAIT_SECS, "the abandoned call to reach the server", || {
            let f = fake.lines();
            async move { f.iter().filter(|l| l.as_str() == "tools/call").count() == 2 }
        })
        .await;
        exec(&h, "CALL_TASK:abort()").await;
        wait_until(WAIT_SECS, "the cancellation of the abandoned call", || {
            let f = fake.lines();
            async move { f.iter().filter(|l| l.starts_with("notify notifications/cancelled")).count() == 2 }
        })
        .await;
        exec(&h, "CL:close()").await;
        h.shutdown().await;
    })
    .await
}
