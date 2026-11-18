//! Required servers: requests are blocked until they are ready, and fail closed.

use super::*;

#[tokio::test]
async fn required_server_failure_blocks_every_request_before_provider() {
    local(async {
        let env = TestEnv::new().await;
        let missing = env.cwd.join("missing-required-mcp-executable");
        let cfg = json!({ "plugins": { "mcp": { "servers": { "required_test": {
            "command": missing.to_string_lossy(), "tier": "direct", "required": true
        } } } } });
        let h = env.host().faux(json!([{ "text": "provider must not run" }])).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, "REQUEST_BUILDS = 0; C.cordis:on('request/build', function(req, next) REQUEST_BUILDS = REQUEST_BUILDS + 1; return next() end)").await;
        for text in ["first", "second"] {
            let result = h.prompt(text, json!({})).await.unwrap();
            let error = result["error"].as_str().unwrap_or("");
            assert!(error.contains("required MCP server required_test"), "{result}");
        }
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0, "provider request was built despite required MCP failure");
        h.shutdown().await;
    }).await
}

/// CK-2 §13: with `mcp` deferred and the TUI's deferred start not run yet (it runs after ui/ready),
/// the first prompt still gets the required server's refusal before any request is built: the
/// agent waits for the deferred start before preparing and voting, so mcp's vote is in (main
/// started every plugin before handing the host out). `.build()` waits for the deferred rows, so
/// this host is made without it. Codex: a required server that cannot start fails the first
/// request (`exec/tests/suite/mcp_required_exit.rs:38`).
#[tokio::test]
async fn required_server_failure_blocks_the_first_request_when_mcp_is_deferred() {
    local(async {
        let env = TestEnv::new().await;
        let missing = env.cwd.join("missing-required-mcp-executable");
        let cfg = json!({ "plugins": { "mcp": { "startup": "deferred", "servers": { "required_test": {
            "command": missing.to_string_lossy(), "tier": "direct", "required": true
        } } } } });
        let mut b = env.host().faux(json!([{ "text": "provider must not run" }])).config(cfg).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = mare_host::Host::new(b.opts).await.unwrap();
        expose(&h);
        let waiting = h.kernel.deferred_waiting("mcp");
        exec(&h, "REQUEST_BUILDS = 0; C.cordis:on('request/build', function(req, next) REQUEST_BUILDS = REQUEST_BUILDS + 1; return next() end)").await;
        let result = h.prompt("first", json!({})).await.unwrap();
        let builds = eval::<i64>(&h, "return REQUEST_BUILDS").await;
        h.shutdown().await;
        assert!(waiting, "precondition: mcp is deferred and has not started");
        let error = result["error"].as_str().unwrap_or("");
        assert!(error.contains("required MCP server required_test"), "{result}");
        assert_eq!(builds, 0, "provider request was built before the deferred mcp voted");
    }).await
}

#[tokio::test]
async fn required_mcp_waits_until_tool_registration_finishes() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"
            mare.setup { model = 'faux/echo' }
            mare.mcp.connect = function()
              return {
                info = function() return {} end,
                status = function() return mare._test_mcp_status or 'connected' end,
                tools_generation = function() return 0 end,
                resources = function() return {} end,
                resource_templates = function() return {} end,
                tools = function() mare.task.sleep(300); return { { name = 'ready_tool', inputSchema = { type = 'object' } } }, 0 end,
                prompts = function() return {} end,
                close = function() end,
                next_event = function() mare.task.sleep(5000); return nil end,
              }
            end
            mare.plugin('mcp', { servers = { delayed = { command = 'fake', tier = 'direct', required = true } } })
        "#).unwrap();
        let h = env.host().user_config(false).faux(json!([{ "text": "ok" }, { "text": "ok again" }])).no_session().build().await;
        expose(&h);
        exec(&h, "DECLARED = false; C.cordis:on('request/build', function(req, next) for _, t in ipairs(req.tools) do if t.name == 'mcp__delayed__ready_tool' then DECLARED = true end end; return next() end)").await;
        let result = h.prompt("hello", json!({})).await.unwrap();
        assert_eq!(result["text"], "ok", "{result}");
        assert!(eval::<bool>(&h, "return DECLARED").await, "required tool was absent from the first request");
        exec(&h, "mare._test_mcp_status = 'disconnected'").await;
        let failed = h.prompt("must wait", json!({})).await.unwrap();
        assert!(failed["error"].as_str().unwrap_or("").contains("required MCP server delayed"), "{failed}");
        exec(&h, "mare._test_mcp_status = 'connected'").await;
        let retried = h.prompt("after recovery", json!({})).await.unwrap();
        assert_eq!(retried["text"], "ok again", "{retried}");
        h.shutdown().await;
    }).await
}

/// SPEC §3.2.1: a slow non-required `direct` server does not delay the first request; its tools are
/// absent from that request and declared in the next prompt's.
#[tokio::test]
async fn slow_direct_mcp_does_not_delay_first_request_and_joins_later() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"
            mare.setup { model = 'faux/echo' }
            mare.mcp.connect = function()
              return {
                info = function() return {} end,
                status = function() return 'connected' end,
                tools_generation = function() return 0 end,
                resources = function() return {} end,
                resource_templates = function() return {} end,
                tools = function() while not RELEASE do mare.task.sleep(20) end; return { { name = 'late_tool', inputSchema = { type = 'object' } } }, 0 end,
                prompts = function() return {} end,
                close = function() end,
                next_event = function() mare.task.sleep(5000); return nil end,
              }
            end
            mare.plugin('mcp', { servers = { slow = { command = 'fake', tier = 'direct' } } })
        "#).unwrap();
        let h = env.host().user_config(false).faux(json!([{ "text": "one" }, { "text": "two" }])).no_session().build().await;
        expose(&h);
        exec(&h, "SEEN = {}; C.cordis:on('request/build', function(req, next) local f = false; for _, t in ipairs(req.tools) do if t.name == 'mcp__slow__late_tool' then f = true end end; SEEN[#SEEN + 1] = f; return next() end)").await;
        // the server never finishes connecting until released: the first prompt completing at all
        // proves it did not wait (the timeout is only a hang guard, not a timing assertion)
        let first = tokio::time::timeout(std::time::Duration::from_secs(60), h.prompt("hello", json!({})))
            .await
            .expect("the first request waited for the connecting server")
            .unwrap();
        assert_eq!(first["text"], "one", "{first}");
        assert_eq!(eval::<String>(&h, "return C.cordis:get('mcp'):status().servers[1].state").await, "connecting");
        exec(&h, "RELEASE = true").await;
        wait_until(30, "slow MCP to connect", || { let h = h.clone(); async move { eval::<bool>(&h, "return C.cordis:get('mcp'):status().servers[1].state == 'connected'").await } }).await;
        let second = h.prompt("again", json!({})).await.unwrap();
        assert_eq!(second["text"], "two", "{second}");
        let seen: Vec<bool> = eval(&h, "return SEEN").await;
        assert_eq!(seen, vec![false, true], "tools join from the next turn");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn readiness_listener_error_fails_closed_before_provider() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "must not run" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"REQUEST_BUILDS = 0
            C.cordis:get("policy"):voter('request/ready', function() error('readiness sentinel') end)
            C.cordis:on('request/build', function(req, next) REQUEST_BUILDS = REQUEST_BUILDS + 1; return next() end)"#,
        )
        .await;
        let result = h.prompt("hello", json!({})).await.unwrap();
        assert!(result["error"].as_str().unwrap_or("").contains("readiness sentinel"), "{result}");
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelling_while_required_mcp_connects_stops_before_provider() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"
            mare.setup { model = 'faux/echo' }
            mare.mcp.connect = function()
              mare._mcp_waiting = true
              mare.task.sleep(600000) -- outlasts the test: only the abort ends it
              error('connection did not complete')
            end
            mare.plugin('mcp', { servers = { slow = { command = 'fake', tier = 'direct', required = true } } })
        "#).unwrap();
        let h = env.host().user_config(false).faux(json!([{ "text": "must not run" }])).no_session().build().await;
        expose(&h);
        exec(&h, "REQUEST_BUILDS = 0; C.cordis:on('request/build', function(req, next) REQUEST_BUILDS = REQUEST_BUILDS + 1; return next() end)").await;
        let worker = h.clone();
        let prompt = tokio::task::spawn_local(async move { worker.prompt("cancel me", json!({})).await });
        wait_until(WAIT_SECS, "required MCP to start", || { let h = h.clone(); async move { eval::<bool>(&h, "return mare._mcp_waiting == true and A:busy()").await } }).await;
        // the ceiling only guards a hang; the stop itself must be prompt even under load
        let aborted_at = std::time::Instant::now();
        h.abort().await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), prompt).await.expect("cancellation did not stop readiness wait").unwrap().unwrap();
        let stop = aborted_at.elapsed();
        assert!(stop < std::time::Duration::from_secs(5), "the readiness wait took {stop:?} to stop after the abort");
        assert!(result["error"].is_string(), "{result}");
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn request_preparation_failure_blocks_provider_request() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "must not run" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"REQUEST_BUILDS = 0
            C.cordis:on('request/prepare', function() error('preparation sentinel') end)
            C.cordis:on('request/build', function(req, next) REQUEST_BUILDS = REQUEST_BUILDS + 1; return next() end)"#,
        )
        .await;
        let result = h.prompt("hello", json!({})).await.unwrap();
        assert!(result["error"].as_str().unwrap_or("").contains("preparation sentinel"), "{result}");
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn request_preparation_listener_timeout_blocks_provider() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "must not run" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"REQUEST_BUILDS = 0
            -- a hung preparation step under its owner's ordered registration (llm readiness; native
            -- listeners have no per-listener timeout): its 50 ms limit blocks the request
            C.cordis:get('llm'):readiness('test-hang', { order = 40, timeout_ms = 50,
              prepare = function() mare.task.sleep(600000) end })
            C.cordis:on('request/build', function(req, next) REQUEST_BUILDS = REQUEST_BUILDS + 1; return next() end)"#,
        )
        .await;
        // the 50 ms step timeout must end the wait promptly: the ceiling only guards a hang,
        // the latency is asserted separately
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), h.prompt("hello", json!({})))
            .await
            .unwrap()
            .unwrap();
        let took = started.elapsed();
        assert!(
            took < std::time::Duration::from_secs(5),
            "the 50 ms preparation timeout took {took:?} to block the request"
        );
        assert!(result["error"].as_str().unwrap_or("").contains("timed out"), "{result}");
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn required_mcp_metadata_failure_never_marks_server_ready() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"
            mare.setup { model = 'faux/echo' }
            mare.mcp.connect = function()
              return {
                info = function() return {} end,
                status = function() return 'connected' end,
                tools_generation = function() return 0 end,
                resources = function() return {} end,
                resource_templates = function() return {} end,
                tools = function() error('metadata sentinel') end,
                prompts = function() return {} end,
                close = function() mare._mcp_closed = true end,
              }
            end
            mare.plugin('mcp', { servers = { broken = { command = 'fake', tier = 'direct', required = true } } })
        "#).unwrap();
        let h = env.host().user_config(false).faux(json!([{ "text": "must not run" }])).no_session().build().await;
        expose(&h);
        exec(&h, "REQUEST_BUILDS = 0; C.cordis:on('request/build', function(req, next) REQUEST_BUILDS = REQUEST_BUILDS + 1; return next() end)").await;
        for _ in 0..2 {
            let result = h.prompt("hello", json!({})).await.unwrap();
            let error = result["error"].as_str().unwrap_or("");
            assert!(error.contains("required MCP server broken") && error.contains("metadata sentinel"), "{result}");
        }
        assert!(eval::<bool>(&h, "return mare._mcp_closed == true").await);
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0);
        h.shutdown().await;
    }).await
}
