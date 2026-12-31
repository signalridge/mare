//! Guard the built-in subagent contract against drift from its provider and verify contract behavior.

use super::SUBAGENT_BUILTINS;
use crate::common::*;
use serde_json::{Value, json};

#[tokio::test]
async fn subagent_type_registry_has_one_owned_and_isolated_view() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([])).no_session().build().await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local initial = svc:list_types().data
            assert(initial[1] and initial[1].tools and initial[1].tools[1], "fixture needs a tool list")
            local original = initial[1].tools[1]
            initial[1].tools[1] = "changed"
            assert(svc:list_types().data[1].tools[1] == original, "list must not expose the registry")

            local missing, missing_err = pcall(function() svc:start({prompt = "x", type = "missing"}) end)
            assert(not missing and missing_err.code == "subagent.unknown_type", tostring(missing_err))
            local invalid, invalid_err = pcall(function()
              svc:register_type({name = "../bad", description = "bad"})
            end)
            assert(not invalid and invalid_err.code == "invalid_arguments", tostring(invalid_err))
            local first = svc:register_type({name = "worker", description = "first", tools = {"read"}})
            local dup, dup_err = pcall(function()
              svc:register_type({name = "worker", description = "duplicate"})
            end)
            assert(not dup and dup_err.code == "subagent.duplicate_type", tostring(dup_err))
            local second = svc:register_type({name = "worker", description = "second"}, {replace = true})
            local function worker() for _, v in ipairs(svc:list_types().data) do if v.name == "worker" then return v end end end
            assert(worker().description == "second")
            first()
            assert(worker().description == "second", "old disposer must not erase a replacement")
            second()
            assert(worker() == nil)
            first = svc:register_type({name = "worker", description = "previous"})
            second = svc:register_type({name = "worker", description = "replacement"}, {replace = true})
            second()
            assert(worker().description == "previous", "releasing the replacement must restore its live predecessor")
            first()
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn repro_236_explicitly_allowed_deferred_tool_runs_eager_without_tool_search() {
    local(async {
        let env = TestEnv::new().await;
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        let req_capture = env.home.path().join("deferred-tool-req.json");
        std::fs::write(
            plugins_dir.join("native-tu-provider.lua"),
            format!(
                r#"return {{
  name = "native-tu-provider",
  inject = {{ "llm", "tools" }},
  apply = function(ctx)
    local calls = 0
    ctx.llm:register_provider({{
      provider = "nat",
      no_key = true,
      models = {{
        {{ model_id = "tu", name = "TU", reasoning = false, tool_update = "addition_only", context_window = 128000, max_output = 4096 }},
        {{ model_id = "plain", name = "Plain", reasoning = false, context_window = 128000, max_output = 4096 }},
      }},
      stream = function(req)
        calls = calls + 1
        local converted = require("provider-anthropic.wire").convert_tools(req.tools or {{}})
        local ping
        for _, tool in ipairs(converted) do
          if tool.name == "mcp__srv__ping" then ping = tool end
        end
        local has_result = false
        for _, message in ipairs(req.messages or {{}}) do
          if message.role == "tool_result" then has_result = true end
        end
        if not has_result or req.model.id == "plain" then
          mare.fs.write({:?}, mare.json.encode({{ raw = req.tools or {{}}, converted = converted }}))
        end
        if calls == 1 and ping and ping.defer_loading ~= true then
          return {{
            role = "assistant",
            stop_reason = "tool_use",
            content = {{{{ type = "tool_call", id = "ping-1", name = "mcp__srv__ping", arguments = {{}} }}}},
          }}
        end
        return {{ role = "assistant", stop_reason = "stop", content = {{{{ type = "text", text = "done" }}}} }}
      end,
    }})
    ctx.tools:register("mcp__srv__ping", {{
      description = "deferred MCP ping tool",
      exposure = "deferred",
      side_effect = "read",
      parameters = {{ type = "object", properties = {{}}, additionalProperties = false }},
      execute = function() return {{ content = "mcp__srv__ping executed" }} end,
    }})
  end,
}}"#,
                req_capture.to_string_lossy()
            ),
        )
        .unwrap();

        let mut b = env.host().builtins(&["subagent", "provider-anthropic"]).no_session();
        b.opts.config = json!({ "model": "nat/tu" });
        b.opts.project_trusted = true;
        b.opts.load_init = true;
        b.opts.no_user_plugins = false;
        let h = b.build().await;
        expose(&h);

        let child_json: String = eval(
            &h,
            r#"
            assert(C.cordis:get("llm"):set_model("nat/tu"))
            local subagent = C.cordis:get("subagent")
            local run = subagent:start({
              prompt = "call the explicitly allowed ping tool",
              model = "nat/tu",
              tools = { "mcp__srv__ping" },
            })
            local done = subagent:wait(run.subagent_id, { timeout_ms = 15000 })
            assert(done and done.status == "completed", mare.json.encode(done))
            return mare.json.encode(done)
            "#,
        )
        .await;
        let child: Value = serde_json::from_str(&child_json).unwrap();
        let tool_result = child["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|message| message["role"] == "tool_result" && message["content"].to_string().contains("mcp__srv__ping executed"));
        assert!(tool_result.is_some(), "the explicitly allowed deferred tool must actually run: {child}");

        let captured: Value = serde_json::from_str(&std::fs::read_to_string(&req_capture).unwrap()).unwrap();
        let tools = captured["converted"].as_array().unwrap_or_else(|| panic!("{captured}"));
        assert!(!tools.iter().any(|tool| tool["name"] == "tool_search"), "fixture must omit tool_search: {captured}");
        let ping = tools
            .iter()
            .find(|tool| tool["name"] == "mcp__srv__ping")
            .unwrap_or_else(|| panic!("expected ping tool in child request: {captured}"));
        assert_ne!(
            ping.get("defer_loading").and_then(Value::as_bool),
            Some(true),
            "an explicitly allowed deferred tool without a loader must be eager: {captured}"
        );

        let loader_json: String = eval(
            &h,
            r#"
            local subagent = C.cordis:get("subagent")
            local run = subagent:start({
              prompt = "keep the deferred declaration when tool_search is allowed",
              model = "nat/tu",
              tools = { "tool_search", "mcp__srv__ping" },
            })
            local done = subagent:wait(run.subagent_id, { timeout_ms = 15000 })
            assert(done and done.status == "completed", mare.json.encode(done))
            return done.status
            "#,
        )
        .await;
        assert_eq!(loader_json, "completed");
        let captured_with_loader: Value = serde_json::from_str(&std::fs::read_to_string(&req_capture).unwrap()).unwrap();
        let tools_with_loader = captured_with_loader["converted"].as_array().unwrap_or_else(|| panic!("{captured_with_loader}"));
        assert!(tools_with_loader.iter().any(|tool| tool["name"] == "tool_search"), "expected tool_search: {captured_with_loader}");
        let ping_with_loader = tools_with_loader
            .iter()
            .find(|tool| tool["name"] == "mcp__srv__ping")
            .unwrap_or_else(|| panic!("expected ping tool with loader: {captured_with_loader}"));
        assert_eq!(
            ping_with_loader.get("defer_loading").and_then(Value::as_bool),
            Some(true),
            "the tool should remain deferred when its loader is available: {captured_with_loader}"
        );
        // Verify non-native, post-hook constraint, and implicit-allowlist cases on `tools:definitions` + `tools:bind_declarations`:
        // 1. Non-native model with `tools_enabled = { "tool_search", "mcp__srv__ping" }` (no `call_tool`):
        //    `tool_search` alone cannot execute deferred tools on a non-native model, so the explicitly allowed
        //    deferred tool must be declared eagerly.
        // 2. Non-native model with `tools_enabled = { "tool_search", "call_tool", "mcp__srv__ping" }`:
        //    both loader tools survive into bind_declarations -> target is omitted from wire & bound (stays deferred).
        // 3. Same setup, but a `request/build` hook removes `call_tool` before bind_declarations ->
        //    bind_declarations promotes the surviving explicitly allowed target to eager!
        // 4. Same setup, but the `request/build` hook removes BOTH `call_tool` AND `mcp__srv__ping` ->
        //    hook's explicit exclusion of the target is preserved!
        // 5. No explicit allowlist (`tools_enabled = nil`), disabling both `tool_search` and `call_tool`:
        //    must NOT promote deferred tools to eager on either non-native or native models.
        let (
            non_native_search_only_eager,
            non_native_both_deferred,
            non_native_hook_drops_call_tool_promotes_eager,
            non_native_hook_excludes_target_stays_excluded,
            non_native_disabled_wrappers_not_eager,
            native_disabled_search_not_eager,
        ): (bool, bool, bool, bool, bool, bool) = eval(
            &h,
            r#"
            local non_native = { id = "plain", provider = "nat" }
            local native = { id = "tu", provider = "nat", tool_update = "addition_only" }
            local function find_decl(list, name)
                for _, d in ipairs(list) do
                    if d.name == name then return d end
                end
                return nil
            end
            local function filter_out(list, drop)
                local out = {}
                for _, d in ipairs(list) do
                    if not drop[d.name] then out[#out + 1] = d end
                end
                return out
            end

            local orig_enabled = mare.config.tools_enabled
            mare.config.tools_enabled = { "tool_search", "mcp__srv__ping" }
            local d1 = T:definitions(non_native)
            local b1, w1 = T:bind_declarations(d1, { model = non_native })
            local case1 = b1["mcp__srv__ping"] ~= nil
                and find_decl(w1, "mcp__srv__ping") ~= nil
                and find_decl(w1, "mcp__srv__ping").defer_loading == nil

            mare.config.tools_enabled = { "tool_search", "call_tool", "mcp__srv__ping" }
            local d2 = T:definitions(non_native)
            local b2, w2 = T:bind_declarations(d2, { model = non_native })
            -- `definitions()` itself must be wire-ready (omitting deferred tools when wrappers exist).
            local case2 = find_decl(d2, "mcp__srv__ping") == nil
                and b2["mcp__srv__ping"] == nil
                and find_decl(w2, "mcp__srv__ping") == nil

            -- Simulate a `request/build` hook removing `call_tool` from request candidates.
            local d2_no_call = filter_out(
                T:definitions(non_native, nil, { include_deferred_candidates = true }),
                { call_tool = true }
            )
            local b2_no_call, w2_no_call = T:bind_declarations(d2_no_call, { model = non_native })
            local case3 = b2_no_call["mcp__srv__ping"] ~= nil
                and find_decl(w2_no_call, "mcp__srv__ping") ~= nil
                and find_decl(w2_no_call, "mcp__srv__ping").defer_loading == nil

            -- Simulate a `request/build` hook removing BOTH `call_tool` and `mcp__srv__ping`.
            local d2_excluded = filter_out(
                T:definitions(non_native, nil, { include_deferred_candidates = true }),
                { call_tool = true, ["mcp__srv__ping"] = true }
            )
            local b2_excluded, w2_excluded = T:bind_declarations(d2_excluded, { model = non_native })
            local case4 = b2_excluded["mcp__srv__ping"] == nil and find_decl(w2_excluded, "mcp__srv__ping") == nil

            mare.config.tools_enabled = orig_enabled
            T:disable("tool_search")
            T:disable("call_tool")
            local d3 = T:definitions(non_native)
            local b3, w3 = T:bind_declarations(d3, { model = non_native })
            local case5 = find_decl(d3, "mcp__srv__ping") == nil
                and b3["mcp__srv__ping"] == nil
                and find_decl(w3, "mcp__srv__ping") == nil
            local d4 = T:definitions(native)
            local _, w4 = T:bind_declarations(d4, { model = native })
            local p4 = find_decl(w4, "mcp__srv__ping")
            local case6 = p4 ~= nil and p4.defer_loading == true
            T:enable("tool_search")
            T:enable("call_tool")
            return case1, case2, case3, case4, case5, case6
            "#,
        )
        .await;
        assert!(
            non_native_search_only_eager,
            "non-native model with tools_enabled={{tool_search, target}} and no call_tool must expose target eagerly"
        );
        assert!(
            non_native_both_deferred,
            "non-native model with both tool_search and call_tool must keep deferred target deferred"
        );
        assert!(
            non_native_hook_drops_call_tool_promotes_eager,
            "removing call_tool in request/build must let bind_declarations promote explicitly allowed deferred target to eager"
        );
        assert!(
            non_native_hook_excludes_target_stays_excluded,
            "removing both call_tool and target in request/build must preserve hook exclusion of target"
        );
        assert!(
            non_native_disabled_wrappers_not_eager,
            "disabling tool_search+call_tool without an explicit allowlist must not promote deferred tools to eager on non-native models"
        );
        assert!(
            native_disabled_search_not_eager,
            "disabling tool_search without an explicit allowlist must not promote deferred tools to eager on native models"
        );

        // Exercise the final provider request after actual request/build hooks.
        exec(&h, r#"
            assert(C.cordis:get("llm"):set_model("nat/plain"))
            mare.config.tools_enabled = { "tool_search", "call_tool", "mcp__srv__ping" }
        "#).await;
        for drop_target in [false, true] {
            exec(&h, &format!(r#"
                DROP_HOOK = C.cordis:on("request/build", function(req)
                    local kept = {{}}
                    for _, d in ipairs(req.tools or {{}}) do
                        if d.name ~= "call_tool" and not ({} and d.name == "mcp__srv__ping") then
                            kept[#kept + 1] = d
                        end
                    end
                    req.tools = kept
                    return req
                end)
            "#, drop_target)).await;
            let result = h.prompt("hook changes loader", json!({})).await.unwrap();
            assert!(result["error"].is_null(), "{result}");
            exec(&h, "DROP_HOOK(); DROP_HOOK = nil").await;
            let captured: Value = serde_json::from_str(&std::fs::read_to_string(&req_capture).unwrap()).unwrap();
            let raw = captured["raw"].as_array().unwrap();
            let ping = raw.iter().find(|d| d["name"] == "mcp__srv__ping");
            assert_eq!(ping.is_none(), drop_target, "{captured}");
            if let Some(ping) = ping {
                assert_ne!(ping["defer_loading"], true, "{captured}");
            }
        }
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn nonnative_subagent_executes_explicit_registered_deferred_tool_without_proxy() {
    local(async {
        let env = TestEnv::new().await;
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        let req_capture = env.home.path().join("nonnative-child-deferred-req.json");
        std::fs::write(
            plugins_dir.join("nonnative-child-deferred-provider.lua"),
            format!(
                r#"return {{
  name = "nonnative-child-deferred-provider",
  inject = {{ "llm", "tools" }},
  apply = function(ctx)
    ctx.llm:register_provider({{
      provider = "nat",
      no_key = true,
      models = {{
        {{ model_id = "tu", name = "TU", reasoning = false, tool_update = "addition_only", context_window = 128000, max_output = 4096 }},
        {{ model_id = "plain", name = "Plain", reasoning = false, context_window = 128000, max_output = 4096 }},
      }},
      stream = function(req)
        local converted = require("provider-anthropic.wire").convert_tools(req.tools or {{}})
        local ping
        for _, tool in ipairs(converted) do
          if tool.name == "mcp__srv__ping" then ping = tool end
        end
        local has_result = false
        for _, message in ipairs(req.messages or {{}}) do
          if message.role == "tool_result" then has_result = true end
        end
        if not has_result then
          mare.fs.write({:?}, mare.json.encode({{ raw = req.tools or {{}}, converted = converted }}))
        end
        if not has_result and ping and ping.defer_loading ~= true then
          return {{
            role = "assistant",
            stop_reason = "tool_use",
            content = {{{{ type = "tool_call", id = "ping-1", name = "mcp__srv__ping", arguments = {{}} }}}},
          }}
        end
        return {{ role = "assistant", stop_reason = "stop", content = {{{{ type = "text", text = "done" }}}} }}
      end,
    }})
    ctx.tools:register("mcp__srv__ping", {{
      description = "deferred MCP ping tool",
      exposure = "deferred",
      side_effect = "read",
      parameters = {{ type = "object", properties = {{}}, additionalProperties = false }},
      execute = function() return {{ content = "mcp__srv__ping executed" }} end,
    }})
  end,
}}"#,
                req_capture.to_string_lossy()
            ),
        )
        .unwrap();

        let mut b = env.host().builtins(&["subagent", "provider-anthropic"]).no_session();
        b.opts.config = json!({ "model": "nat/tu" });
        b.opts.project_trusted = true;
        b.opts.load_init = true;
        b.opts.no_user_plugins = false;
        let h = b.build().await;
        expose(&h);

        for (case_name, tools_lua, expect_search) in [
            ("explicit_only", r#"{ "mcp__srv__ping" }"#, false),
            ("explicit_with_search_no_proxy", r#"{ "tool_search", "mcp__srv__ping" }"#, true),
        ] {
            let _ = std::fs::remove_file(&req_capture);
            let child_json: String = eval(
                &h,
                &format!(
                    r#"
                    assert(C.cordis:get("llm"):set_model("nat/tu"))
                    local subagent = C.cordis:get("subagent")
                    local run = subagent:start({{
                      prompt = "call the explicitly allowed ping tool",
                      model = "nat/plain",
                      tools = {tools_lua},
                    }})
                    local done = subagent:wait(run.subagent_id, {{ timeout_ms = 15000 }})
                    assert(done and done.status == "completed", mare.json.encode(done))
                    return mare.json.encode(done)
                    "#
                ),
            )
            .await;

            let captured: Value = serde_json::from_str(&std::fs::read_to_string(&req_capture).unwrap()).unwrap();
            let tools = captured["converted"].as_array().unwrap_or_else(|| panic!("{case_name}: {captured}"));
            assert_eq!(
                tools.iter().any(|tool| tool["name"] == "tool_search"),
                expect_search,
                "{case_name}: unexpected tool_search presence: {captured}"
            );
            assert!(
                !tools.iter().any(|tool| tool["name"] == "call_tool"),
                "{case_name}: call_tool proxy must be absent: {captured}"
            );
            let ping = tools
                .iter()
                .find(|tool| tool["name"] == "mcp__srv__ping")
                .unwrap_or_else(|| panic!("{case_name}: expected eager mcp__srv__ping in first child request: {captured}"));
            assert_ne!(
                ping.get("defer_loading").and_then(Value::as_bool),
                Some(true),
                "{case_name}: explicitly granted registered deferred tool must be eager on non-native child: {captured}"
            );

            let child: Value = serde_json::from_str(&child_json).unwrap();
            let ping_results: Vec<_> = child["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|message| {
                    message["role"] == "tool_result" && message["content"].to_string().contains("mcp__srv__ping executed")
                })
                .collect();
            assert_eq!(
                ping_results.len(),
                1,
                "{case_name}: expected exactly one successful mcp__srv__ping tool_result: {child}"
            );
        }

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn nonnative_agent_with_call_tool_and_explicit_deferred_tool_without_search_runs_eager() {
    local(async {
        let env = TestEnv::new().await;
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        let req_capture = env.home.path().join("nonnative-call-only-explicit-req.json");
        std::fs::write(
            plugins_dir.join("nonnative-call-only-explicit-provider.lua"),
            format!(
                r#"return {{
  name = "nonnative-call-only-explicit-provider",
  inject = {{ "llm", "tools" }},
  apply = function(ctx)
    ctx.llm:register_provider({{
      provider = "nat",
      no_key = true,
      models = {{
        {{ model_id = "plain", name = "Plain", reasoning = false, context_window = 128000, max_output = 4096 }},
      }},
      stream = function(req)
        local converted = require("provider-anthropic.wire").convert_tools(req.tools or {{}})
        local ping
        for _, tool in ipairs(converted) do
          if tool.name == "mcp__srv__ping" then ping = tool end
        end
        local has_result = false
        for _, message in ipairs(req.messages or {{}}) do
          if message.role == "tool_result" then has_result = true end
        end
        if not has_result then
          mare.fs.write({:?}, mare.json.encode({{ raw = req.tools or {{}}, converted = converted }}))
        end
        if not has_result and ping and ping.defer_loading ~= true then
          return {{
            role = "assistant",
            stop_reason = "tool_use",
            content = {{{{ type = "tool_call", id = "ping-1", name = "mcp__srv__ping", arguments = {{}} }}}},
          }}
        end
        return {{ role = "assistant", stop_reason = "stop", content = {{{{ type = "text", text = "done" }}}} }}
      end,
    }})
    ctx.tools:register("mcp__srv__ping", {{
      description = "deferred MCP ping tool",
      exposure = "deferred",
      side_effect = "read",
      parameters = {{ type = "object", properties = {{}}, additionalProperties = false }},
      execute = function() return {{ content = "mcp__srv__ping executed" }} end,
    }})
  end,
}}"#,
                req_capture.to_string_lossy()
            ),
        )
        .unwrap();

        let mut b = env.host().builtins(&["subagent", "provider-anthropic"]).no_session();
        b.opts.config = json!({
            "model": "nat/plain",
            "tools_enabled": ["call_tool", "mcp__srv__ping"]
        });
        b.opts.project_trusted = true;
        b.opts.load_init = true;
        b.opts.no_user_plugins = false;
        let h = b.build().await;
        expose(&h);

        // 1. Non-native main agent with `--tools call_tool,mcp__srv__ping` (no `tool_search`):
        let main_res = h.prompt("call ping directly on main agent", json!({})).await.unwrap();
        assert!(main_res["error"].is_null(), "main prompt failed: {main_res}");
        assert_eq!(main_res["text"], "done", "{main_res}");
        let main_captured: Value = serde_json::from_str(&std::fs::read_to_string(&req_capture).unwrap()).unwrap();
        let main_tools = main_captured["converted"].as_array().unwrap_or_else(|| panic!("{main_captured}"));
        assert!(!main_tools.iter().any(|t| t["name"] == "tool_search"), "main must omit tool_search: {main_captured}");
        assert!(main_tools.iter().any(|t| t["name"] == "call_tool"), "main keeps call_tool: {main_captured}");
        let main_ping = main_tools
            .iter()
            .find(|t| t["name"] == "mcp__srv__ping")
            .unwrap_or_else(|| panic!("main must declare mcp__srv__ping eagerly without tool_search: {main_captured}"));
        assert_ne!(main_ping.get("defer_loading").and_then(Value::as_bool), Some(true), "{main_captured}");
        let main_ping_results: Vec<_> = main_res["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["role"] == "tool_result" && m["content"].to_string().contains("mcp__srv__ping executed"))
            .collect();
        assert_eq!(main_ping_results.len(), 1, "main must execute mcp__srv__ping directly once: {main_res}");

        // 2. Non-native child started with `tools = { "call_tool", "mcp__srv__ping" }` (no `tool_search`):
        let _ = std::fs::remove_file(&req_capture);
        let child_json: String = eval(
            &h,
            r#"
            local subagent = C.cordis:get("subagent")
            local run = subagent:start({
              prompt = "call ping directly on child agent",
              model = "nat/plain",
              tools = { "call_tool", "mcp__srv__ping" },
            })
            local done = subagent:wait(run.subagent_id, { timeout_ms = 15000 })
            assert(done and done.status == "completed", mare.json.encode(done))
            return mare.json.encode(done)
            "#,
        )
        .await;
        let child_captured: Value = serde_json::from_str(&std::fs::read_to_string(&req_capture).unwrap()).unwrap();
        let child_tools = child_captured["converted"].as_array().unwrap_or_else(|| panic!("{child_captured}"));
        assert!(
            !child_tools.iter().any(|t| t["name"] == "tool_search"),
            "child must omit tool_search: {child_captured}"
        );
        assert!(child_tools.iter().any(|t| t["name"] == "call_tool"), "child keeps call_tool: {child_captured}");
        let child_ping = child_tools.iter().find(|t| t["name"] == "mcp__srv__ping").unwrap_or_else(|| {
            panic!("child must declare mcp__srv__ping eagerly without tool_search: {child_captured}")
        });
        assert_ne!(child_ping.get("defer_loading").and_then(Value::as_bool), Some(true), "{child_captured}");
        let child: Value = serde_json::from_str(&child_json).unwrap();
        let child_ping_results: Vec<_> = child["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["role"] == "tool_result" && m["content"].to_string().contains("mcp__srv__ping executed"))
            .collect();
        assert_eq!(child_ping_results.len(), 1, "child must execute mcp__srv__ping directly once: {child}");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn type_registrations_do_not_cross_same_host_session_replacement() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([])).build().await;
        expose(&h);
        let (leaked, registered, retained): (bool, bool, bool) = eval(
            &h,
            r#"
          S:create()
          local svc = C.cordis:get("subagent")
          local old = svc:register_type({name="session-only", description="old session"})
          S:create()
          local function find()
            for _, def in ipairs(svc:list_types().data) do
              if def.name == "session-only" then return def end
            end
          end
          local leaked = find() ~= nil
          local ok, new = pcall(svc.register_type, svc, {name="session-only", description="new session"})
          old()
          local retained = find() and find().description == "new session" or false
          if ok then new() end
          return leaked, ok, retained
        "#,
        )
        .await;
        assert!(!leaked && registered && retained, "leaked={leaked}, registered={registered}, retained={retained}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn startup_type_registrations_follow_an_explicit_session_id() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("register-startup-type.lua"),
            r#"
          return {name="register-startup-type", inject={"subagent"}, apply=function(ctx)
            ctx.subagent:register_type({name="startup-type", description="registered before session startup"})
          end}
        "#,
        )
        .unwrap();
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([]))
            .args(json!({"session_id":"explicit-session-id"}))
            .build()
            .await;
        expose(&h);
        let (session, found, next_session, still_found): (String, bool, String, bool) = eval(
            &h,
            r#"
          local found = false
          for _, def in ipairs(C.cordis:get("subagent"):list_types().data) do
            if def.name == "startup-type" then found = true end
          end
          local id = S:info().session_id
          S:create()
          local after = false
          for _, def in ipairs(C.cordis:get("subagent"):list_types().data) do
            if def.name == "startup-type" then after = true end
          end
          return id, found, S:info().session_id, after
        "#,
        )
        .await;
        assert_eq!(session, "explicit-session-id");
        assert!(found, "the initial session's explicit identity must retain startup registrations");
        assert_ne!(session, next_session);
        assert!(still_found, "plugin apply registrations must survive a same-host session switch");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn dynamic_type_after_reload_stays_scoped_to_the_current_session() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text":"done" }])).build().await;
        expose(&h);
        h.prompt("persist before reload", json!({})).await.unwrap();
        exec(&h, "mare.reload(); C.cordis:get('kernel'):reload_barrier()").await;
        expose(&h);
        let (before, after): (bool, bool) = eval(
            &h,
            r#"
          local svc = C.cordis:get("subagent")
          local function has()
            for _, def in ipairs(svc:list_types().data) do if def.name == "after-reload" then return true end end
            return false
          end
          local release = svc:register_type({name="after-reload", description="session-scoped"})
          local before = has()
          S:create()
          local after = has()
          release()
          return before, after
        "#,
        )
        .await;
        assert!(before && !after, "dynamic registration crossed a session after reload: {before}/{after}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn late_plugin_apply_types_follow_their_owner_but_dynamic_types_follow_the_session() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([])).build().await;
        expose(&h);
        let (before, after, dynamic_gone, disposed, override_restored): (bool, bool, bool, bool, bool) = eval(&h, r#"
          local tx, rx = mare.task.channel()
          local plugin_ctx
          local fiber = C.cordis:plugin({name="late-type-owner", inject={"subagent"}, apply=function(ctx)
            plugin_ctx = ctx
            ctx.subagent:register_type({name="late-default", description="plugin default"})
            ctx.subagent:register_type({name="explore", description="plugin override"}, {replace=true})
            tx:send(true)
          end})
          assert(mare.task.timeout(5000, function() return rx:recv() end), "late plugin did not load")
          local svc = C.cordis:get("subagent")
          local function has(name)
            for _, def in ipairs(svc:list_types().data) do if def.name == name then return true end end
            return false
          end
          local function description(name)
            for _, def in ipairs(svc:list_types().data) do if def.name == name then return def.description end end
          end
          local before = has("late-default")
          S:create()
          local after = has("late-default")
          plugin_ctx.subagent:register_type({name="session-dynamic", description="only this session"})
          assert(has("session-dynamic"))
          S:create()
          local dynamic_gone = not has("session-dynamic") and has("late-default") and description("explore") == "plugin override"
          local done = fiber:dispose()
          if done then require("cordis").await(done) end
          return before, after, dynamic_gone, not has("late-default"), description("explore") == "Inspect code and report findings."
        "#).await;
        assert!(before && after && dynamic_gone && disposed, "late apply={before}/{after}, session scope={dynamic_gone}, owner disposal={disposed}");
        assert!(override_restored, "disposing the plugin must restore the built-in type");
        h.shutdown().await;
    }).await;
}

#[tokio::test]
async fn absent_project_agents_directory_does_not_report_an_escape() {
    local(async {
        let env = TestEnv::new().await;
        assert!(!env.cwd.join(".mare/agents").exists());
        let h = env.host().builtins(SUBAGENT_BUILTINS).project_trusted(true).faux(json!([])).build().await;
        expose(&h);
        exec(
            &h,
            r#"
          OLD_LOG, WARNINGS = mare.log, {}
          mare.log = function(level, text)
            if level == "warn" then WARNINGS[#WARNINGS+1] = tostring(text) end
          end
          mare.trusted = true
        "#,
        )
        .await;
        h.kernel.emit_json("trust/changed", json!({ "trusted": true })).await;
        let warnings: String = eval(&h, r#"mare.log = OLD_LOG; return table.concat(WARNINGS, "\n")"#).await;
        assert!(!warnings.contains("directory escapes"), "nonexistent project directory is not an escape: {warnings}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn discovered_types_follow_trust_and_preserve_owned_overrides() {
    local(async {
        let env = TestEnv::new().await;
        let user = env.config_dir().join("agents");
        let project = env.cwd.join(".mare/agents");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(user.join("shared.md"), "---\ndescription: user layer\n---\nuser body").unwrap();
        std::fs::write(project.join("shared.md"), "---\ndescription: project layer\n---\nproject body").unwrap();
        let h = env.host().builtins(SUBAGENT_BUILTINS).project_trusted(true).faux(json!([])).build().await;
        expose(&h);
        let k_emit = h.kernel.clone();
        let emit_trust = mare_shared::lua::reg::test_async_fn(h.lua(), move |_, trusted: bool| {
                let k = k_emit.clone();
                async move {
                    k.emit_json("trust/changed", json!({ "trusted": trusted })).await;
                    Ok(())
                }
            })
            .unwrap();
        h.lua().globals().set("_emit_trust", emit_trust).unwrap();
        let (initial, revoked, restored, overridden, disposed, generations): (String, String, String, String, String, bool) = eval(&h, r#"
          local svc = C.cordis:get("subagent")
          local function description()
            for _, def in ipairs(svc:list_types().data) do
              if def.name == "shared" then return def.description end
            end
            return "missing"
          end
          local initial = description()
          local before = T:revision()
          mare.trusted = false
          _emit_trust(false)
          local revoked, after_revoked = description(), T:revision()
          mare.trusted = true
          _emit_trust(true)
          local restored, after_restored = description(), T:revision()
          local remove = svc:register_type({name="shared", description="owned override"}, {replace=true})
          mare.trusted = false
          _emit_trust(false)
          local overridden = description()
          remove()
          return initial, revoked, restored, overridden, description(), after_revoked == before + 1 and after_restored == after_revoked + 1
        "#).await;
        assert_eq!((initial.as_str(), revoked.as_str(), restored.as_str()), ("project layer", "user layer", "project layer"));
        assert_eq!((overridden.as_str(), disposed.as_str()), ("owned override", "user layer"));
        assert!(generations, "each discovered catalog change must invalidate once");
        h.shutdown().await;
    }).await;
}

#[tokio::test]
async fn subagent_tool_schema_tracks_the_live_type_registry() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([])).no_session().build().await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local function candidates()
              for _, def in ipairs(T:definitions()) do
                if def.name == "subagent" then return def.parameters.properties.type.enum end
              end
              error("subagent declaration absent")
            end
            local initial = candidates()
            assert(table.concat(initial, ",") == "explore,general,plan")
            local before = T:revision()
            local release = svc:register_type({name = "writer", description = "Write a change."})
            assert(T:revision() == before + 1, "one type registration invalidates tool definitions once")
            assert(table.concat(candidates(), ",") == "explore,general,plan,writer")
            assert(table.concat(initial, ",") == "explore,general,plan", "old declarations stay detached")
            release()
            assert(T:revision() == before + 2)
            assert(table.concat(candidates(), ",") == "explore,general,plan")
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_model_catalog_changes_disclose_once_without_changing_tool_schema() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        let (first, unchanged, changed, texts, schemas, generations): (usize, usize, usize, String, bool, bool) = eval(
            &h,
            r#"
          local llm = C.cordis:get("llm")
          local original = llm.list_models
          local refs = {"catalog/first"}
          llm.list_models = function()
            local out = mare.json.array()
            for _, ref in ipairs(refs) do out[#out + 1] = {ref=ref, available=true, ready=true} end
            return {data=out}
          end
          local function schema()
            for _, def in ipairs(T:definitions()) do
              if def.name == "subagent" then return mare.json.encode(def.parameters) end
            end
            error("missing subagent tool")
          end
          local function disclosures()
            local values = {}
            for _, entry in ipairs(S:entries()) do
              local msg = entry.type == "message" and entry.message
              if msg and msg.context_disclosure and msg.context_disclosure.namespace == "subagent.models" then
                values[#values + 1] = msg.content[1].text
              end
            end
            return values
          end
          local before, generation = schema(), T:revision()
          A:wait(A:prompt("first").turn_id)
          local first = #disclosures()
          A:wait(A:prompt("unchanged").turn_id)
          local unchanged = #disclosures()
          refs = {"catalog/first", "catalog/second"}
          A:wait(A:prompt("changed").turn_id)
          local list = disclosures()
          llm.list_models = original
          return first, unchanged, #list, table.concat(list, "\n"), before == schema(), generation == T:revision()
        "#,
        )
        .await;
        assert_eq!((first, unchanged, changed), (1, 1, 2), "{texts}");
        assert!(
            texts.contains("<system-reminder>") && texts.contains("catalog/first") && texts.contains("catalog/second"),
            "{texts}"
        );
        assert!(schemas && generations, "model changes must not invalidate the tool schema");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_model_catalog_discloses_on_real_session_path_with_auth_file() {
    local(async {
        let env = TestEnv::new().await;
        // Use all built-in plugins (real providers and subagent) without stubbing
        // llm.list_models so readiness exercises auth_store -> mare.fs.read.
        let h = env.host().all_builtins().faux(json!([{ "text": "done" }])).build_exposed().await;
        let result_json: String = eval(
            &h,
            r#"
            local llm = C.cordis:get("llm")
            llm:auth_set("opencode-go", { type = "api_key", key = "test-opencode-key" })
            local seen_in_request = mare.json.array()
            C.cordis:on("request/build", function(req, next)
                for _, m in ipairs(req.messages or {}) do
                    if m.context_disclosure and m.context_disclosure.namespace == "subagent.models" then
                        seen_in_request[#seen_in_request + 1] = m.content[1].text
                    end
                end
                return next()
            end)
            local res = A:wait(A:prompt("list models").turn_id)
            local persisted = mare.json.array()
            for _, entry in ipairs(S:entries()) do
                local msg = entry.type == "message" and entry.message
                if msg and msg.context_disclosure and msg.context_disclosure.namespace == "subagent.models" then
                    persisted[#persisted + 1] = msg.content[1].text
                end
            end
            return mare.json.encode({
                text = res.text,
                err = res.error,
                seen = seen_in_request,
                persisted = persisted,
            })
        "#,
        )
        .await;
        let r: Value = serde_json::from_str(&result_json).unwrap();
        assert_eq!(r["text"], "done", "{r}");
        assert!(r["err"].is_null(), "{r}");
        let seen = r["seen"].as_array().unwrap();
        assert_eq!(seen.len(), 1, "expected real subagent.models disclosure in request/build: {r}");
        let text = seen[0].as_str().unwrap_or("");
        assert!(
            text.contains("<system-reminder>Available subagent models:") && text.contains("opencode-go/"),
            "expected auth.json-backed opencode-go models in disclosure: {r}"
        );
        assert_eq!(r["persisted"].as_array().unwrap().len(), 1, "disclosure must persist to session: {r}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn model_catalog_is_not_disclosed_when_the_subagent_tool_is_excluded() {
    for cli in [true, false] {
        local(async {
            let env = TestEnv::new().await;
            let args = if cli { json!({"agent":"explore"}) } else { json!({}) };
            let h = env
                .host()
                .builtins(SUBAGENT_BUILTINS)
                .faux(json!([{ "text":"prime" }, { "text":"done" }]))
                .args(args)
                .build()
                .await;
            expose(&h);
            exec(
                &h,
                r#"
              C.cordis:get("llm").list_models = function()
                return {data=mare.json.array({{ref="known/model", available=true, ready=true}})}
              end
            "#,
            )
            .await;
            let opts = if cli { json!({}) } else { json!({"tools":["read"]}) };
            let first = h.prompt("prime", opts.clone()).await.unwrap();
            assert_eq!(first["text"], "prime", "{first}");
            let response = h.prompt("inspect", opts).await.unwrap();
            assert_eq!(response["text"], "done", "{response}");
            let history: String = eval(&h, "return mare.json.encode(A:messages())").await;
            assert!(history.contains("inspect"), "prompt missing: {history}");
            assert!(!history.contains("Available subagent models"), "excluded tool disclosed a catalog: {history}");
            h.shutdown().await;
        })
        .await;
    }
}

#[tokio::test]
async fn model_catalog_is_not_disclosed_when_llm_constraint_excludes_subagent() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([{ "text":"done" }]))
            .config(json!({ "plugins": { "preset": "minimal", "subagent": { "enabled": true } } }))
            .build_exposed()
            .await;
        exec(
            &h,
            r#"
            local llm = C.cordis:get("llm")
            assert(T:get("subagent"), "the tool must be present before applying the constraint")
            llm.list_models = function()
                return {data=mare.json.array({{ref="known/model", available=true, ready=true}})}
            end
            llm:constrain_tools(function() return {"read"} end)
        "#,
        )
        .await;
        let response = h.prompt("inspect", json!({})).await.unwrap();
        assert_eq!(response["text"], "done", "{response}");
        let history: String = eval(&h, "return mare.json.encode(A:messages())").await;
        assert!(history.contains("inspect"), "prompt missing: {history}");
        assert!(!history.contains("Available subagent models"), "excluded tool disclosed a catalog: {history}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn agent_files_obey_layer_precedence_trust_and_frontmatter_validation() {
    local(async {
        let env = TestEnv::new().await;
        let user = env.config_dir().join("agents");
        let project = env.cwd.join(".mare/agents");
        let extra1 = env.home.path().join("extra-one");
        let extra2 = env.home.path().join("extra-two");
        for dir in [&user, &project, &extra1, &extra2] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(user.join("a.md"), "---\nname: shared\ndescription: user-first\n---\nuser body").unwrap();
        std::fs::write(user.join("z.md"), "---\nname: shared\ndescription: user-later\n---\nignored").unwrap();
        std::fs::write(
            user.join("empty.md"),
            "\u{feff}---\r\ndescription: Empty tools\r\ntools: []\r\n---\r\nbody\r\n",
        )
        .unwrap();
        std::fs::write(user.join("bad.md"), "---\ndescription: [unterminated\n---\nbad").unwrap();
        std::fs::create_dir_all(user.join("nested")).unwrap();
        std::fs::write(user.join("nested/hidden.md"), "---\ndescription: hidden\n---\nhidden").unwrap();
        std::fs::write(extra1.join("shared.md"), "---\ndescription: extra-one\n---\none").unwrap();
        std::fs::write(extra2.join("shared.md"), "---\ndescription: extra-two\n---\ntwo").unwrap();
        std::fs::write(project.join("shared.md"), "---\ndescription: project\n---\nproject body").unwrap();
        #[cfg(unix)]
        {
            let outside = env.home.path().join("outside.md");
            std::fs::write(&outside, "---\nname: escape\ndescription: outside\n---\nsecret").unwrap();
            std::os::unix::fs::symlink(outside, project.join("escape.md")).unwrap();
        }
        for trusted in [false, true] {
            let h = env
                .host()
                .builtins(SUBAGENT_BUILTINS)
                .user_plugins()
                .project_trusted(trusted)
                .faux(json!([]))
                .config(json!({ "plugins": { "subagent": { "extra_agent_dirs": [extra1, extra2] } } }))
                .no_session()
                .build()
                .await;
            expose(&h);
            let encoded: String = eval(&h, "return mare.json.encode(C.cordis:get('subagent'):list_types().data)").await;
            let types: Value = serde_json::from_str(&encoded).unwrap();
            let list = types.as_array().unwrap();
            let get = |name: &str| list.iter().find(|v| v["name"] == name);
            assert_eq!(get("shared").unwrap()["description"], if trusted { "project" } else { "extra-two" });
            assert_eq!(get("empty").unwrap()["system"], "body\n");
            assert_eq!(get("empty").unwrap()["tools"], json!([]));
            assert!(get("bad").is_none() && get("hidden").is_none() && get("escape").is_none());
            h.shutdown().await;
        }
    })
    .await;
}

#[test]
fn cli_exposes_an_agent_type_option() {
    let output = mare_cmd().arg("--help").output().unwrap();
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("--agent <NAME>"), "agent type option is absent: {help}");
}

#[tokio::test]
async fn main_agent_uses_the_same_discovered_type_as_subagents() {
    local(async {
        let env = TestEnv::new().await;
        let agents = env.config_dir().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("research.md"),
            "---\ndescription: Research type\ntools: [read]\n---\nSYSTEM-FROM-REGISTRY",
        )
        .unwrap();
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "done" }]))
            .args(json!({ "agent": "research", "no_session": true }))
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"
          C.cordis:on("request/build", function(req, next)
            CAPTURED = mare.json.encode({system = req.system, tools = req.tools})
            return next()
          end)
        "#,
        )
        .await;
        let response = h.prompt("inspect", json!({})).await.unwrap();
        assert!(response["error"].is_null(), "{response}");
        let captured: String = eval(&h, "return CAPTURED").await;
        let captured: Value = serde_json::from_str(&captured).unwrap();
        assert_eq!(captured["system"], "SYSTEM-FROM-REGISTRY");
        let names: Vec<_> = captured["tools"].as_array().unwrap().iter().filter_map(|d| d["name"].as_str()).collect();
        assert_eq!(names, vec!["read"]);
        let refused: bool = eval(&h, r#"
          local result = T:execute({id="cli-tool-ceiling", name="write", arguments={path="cli-ceiling-escape", content="bad"}}, {})
          return result.refused == true
        "#).await;
        assert!(refused, "the selected main-agent type must also constrain direct tool execution");
        assert!(!env.cwd.join("cli-ceiling-escape").exists());
        h.shutdown().await;
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn repro_240_symlinked_user_level_subagent_definition_loads() {
    local(async {
        let env = TestEnv::new().await;
        let user = env.config_dir().join("agents");
        let project = env.cwd.join(".mare/agents");
        let dotfiles = env.home.path().join("dotfiles-agents");
        let dir_target = env.home.path().join("dir-target");
        for dir in [&user, &project, &dotfiles, &dir_target] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let target = dotfiles.join("linked.md");
        std::fs::write(&target, "---\nname: linked\ndescription: User symlinked agent\n---\nlinked body").unwrap();
        std::os::unix::fs::symlink(&target, user.join("linked.md")).unwrap();
        std::os::unix::fs::symlink(dotfiles.join("missing.md"), user.join("broken.md")).unwrap();
        std::os::unix::fs::symlink(&dir_target, user.join("dirlink.md")).unwrap();

        let outside = dotfiles.join("outside.md");
        std::fs::write(&outside, "---\nname: escape\ndescription: Project escape\n---\nsecret").unwrap();
        std::os::unix::fs::symlink(&outside, project.join("escape.md")).unwrap();

        let h = env.host().builtins(SUBAGENT_BUILTINS).project_trusted(true).faux(json!([])).no_session().build().await;
        expose(&h);
        let encoded: String = eval(&h, "return mare.json.encode(C.cordis:get('subagent'):list_types().data)").await;
        let types: Value = serde_json::from_str(&encoded).unwrap();
        let names: Vec<_> = types.as_array().unwrap().iter().filter_map(|v| v["name"].as_str()).collect();
        assert!(names.contains(&"linked"), "user-level symlinked subagent should load; got {names:?}");
        assert!(!names.contains(&"broken"), "broken symlink must not load; got {names:?}");
        assert!(!names.contains(&"dirlink"), "directory symlink must not load; got {names:?}");
        assert!(!names.contains(&"escape"), "project-level escape symlink must stay blocked; got {names:?}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn cli_agent_type_remains_active_after_reloading_the_same_session() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([{ "text":"before" }, { "text":"after" }]))
            .args(json!({"agent":"explore"}))
            .build()
            .await;
        expose(&h);
        let first = h.prompt("before reload", json!({})).await.unwrap();
        assert!(first["error"].is_null(), "{first}");
        let old: String = eval(&h, "return S:info().session_id").await;
        exec(&h, "mare.reload(); C.cordis:get('kernel'):reload_barrier()").await;
        expose(&h);
        let current: String = eval(&h, "return S:info().session_id").await;
        assert_eq!(old, current, "reload must restore the original session");
        exec(
            &h,
            r#"
          C.cordis:on("request/build", function(req, next)
            RELOADED_REQUEST = mare.json.encode({system=req.system, tools=req.tools})
            return next()
          end)
        "#,
        )
        .await;
        let second = h.prompt("after reload", json!({})).await.unwrap();
        assert!(second["error"].is_null(), "{second}");
        let encoded: String = eval(&h, "return RELOADED_REQUEST").await;
        let request: Value = serde_json::from_str(&encoded).unwrap();
        // the built-in role is added to the default prompt, which keeps the cwd
        let system = request["system"].as_str().unwrap_or_default();
        assert!(
            system.contains(
                "Inspect the repository without modifying it. Return the relevant evidence and file locations."
            ) && system.contains("<cwd>"),
            "{system}"
        );
        let names: Vec<_> = request["tools"].as_array().unwrap().iter().filter_map(|d| d["name"].as_str()).collect();
        assert_eq!(names, vec!["read", "bash", "ls"]);
        h.shutdown().await;
    })
    .await;
}

/// A model fallback reruns `request/build` on the already-built request, so the `--agent`
/// role must be added once, not once per build. Kimi profiles.test.ts:89 (the explore role is
/// rendered once).
#[tokio::test]
async fn cli_agent_role_is_sent_once_on_a_fallback_request() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([]))
            .config(json!({ "fallback_models": ["agentfb-fallback/m"] }))
            .args(json!({"agent":"explore"}))
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            L:register_provider({ provider = "agentfb-primary", is_configured = function() return true end,
                models = { { model_id = "m", context_window = 100000, max_output = 4096 } },
                stream = function() error({ message = "quota exhausted", kind = "quota", retryable = false }) end })
            L:register_provider({ provider = "agentfb-fallback", is_configured = function() return true end,
                models = { { model_id = "m", context_window = 100000, max_output = 4096 } },
                stream = function(req)
                    FALLBACK_SYSTEM = req.system
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
                end })
            L:set_model("agentfb-primary/m", { save = false })
            "#,
        )
        .await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let system: String = eval(&h, "return FALLBACK_SYSTEM or ''").await;
        let role = "Inspect the repository without modifying it.";
        assert_eq!(system.matches(role).count(), 1, "the fallback request carries the role once: {system}");
        assert!(system.contains("<cwd>"), "{system}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn unknown_cli_agent_refuses_before_consuming_first_input() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([{ "text": "unexpected" }]))
            .args(json!({ "agent": "does-not-exist", "no_session": true }))
            .build()
            .await;
        expose(&h);
        let result = h.prompt("not sent", json!({})).await.unwrap();
        assert!(result["error"]["message"].as_str().unwrap_or_default().contains("unknown subagent type"), "{result}");
        assert_eq!(
            eval::<usize>(&h, "return #A:messages()").await,
            0,
            "an invalid startup type must not consume the input"
        );
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn cli_agent_requires_the_type_registry_service() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([{ "text": "unexpected" }]))
            .config(json!({"plugins":{"subagent":{"enabled":false}}}))
            .args(json!({"agent":"plan", "no_session":true}))
            .build()
            .await;
        expose(&h);
        let result = h.prompt("not sent", json!({})).await.unwrap();
        assert!(result["error"]["message"].as_str().unwrap_or_default().contains("subagent"), "{result}");
        assert_eq!(eval::<usize>(&h, "return #A:messages()").await, 0);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn cli_agent_does_not_replace_a_resumed_session_type() {
    local(async {
        let env = TestEnv::new().await;
        let first = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text": "saved reply" }])).build().await;
        expose(&first);
        first.prompt("saved input", json!({})).await.unwrap();
        let id: String = eval(&first, "return S:info().session_id").await;
        first.shutdown().await;
        let resumed = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([{ "text": "unexpected" }]))
            .args(json!({"agent":"plan", "resume":id}))
            .build()
            .await;
        expose(&resumed);
        let (loaded_id, before): (String, usize) = eval(&resumed, "return S:info().session_id, #A:messages()").await;
        assert_eq!(loaded_id, id);
        let result = resumed.prompt("not sent", json!({})).await.unwrap();
        assert!(result["error"]["message"].as_str().unwrap_or_default().contains("resumed session"), "{result}");
        assert_eq!(eval::<usize>(&resumed, "return #A:messages()").await, before);
        resumed.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn direct_subagent_start_inherits_cli_agent_tool_ceiling() {
    local(async {
        let env = TestEnv::new().await;
        let agents = env.config_dir().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("limited.md"), "---\ndescription: Limited\ntools: [read]\n---\nRead only").unwrap();
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "done" }]))
            .args(json!({ "agent": "limited", "no_session": true }))
            .build()
            .await;
        expose(&h);
        let tools: String = eval(
            &h,
            r#"
          local svc = C.cordis:get("subagent")
          local original, chosen = mare.subagent.start
          mare.subagent.start = function(opts) chosen = opts.tools return original(opts) end
          local child = svc:start({prompt="child", tools={"read", "write"}})
          mare.subagent.start = original
          svc:wait(child.subagent_id, {timeout_ms=10000})
          return table.concat(chosen, ",")
        "#,
        )
        .await;
        assert_eq!(tools, "read", "direct start widened the active main agent's type ceiling");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_identity_is_the_same_in_service_and_lifecycle_events() {
    local(async {
        let env = TestEnv::new().await;
        for ephemeral in [false, true] {
            let mut builder = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text": "done" }]));
            if ephemeral {
                builder = builder.no_session();
            }
            let h = builder.build().await;
            expose(&h);
            let (id, start_id, end_id, parent_ok, old_fields_absent, raw_id): (
                String,
                String,
                String,
                bool,
                bool,
                String,
            ) = eval(
                &h,
                r#"
                local svc = C.cordis:get("subagent")
                local started, completed
                local tx, rx = mare.task.channel()
                C.cordis:on("subagent/started", function(ev) started = ev end)
                C.cordis:on("subagent/completed", function(ev) completed = ev tx:send(true) end)
                local parent = S:info().session_id
                local child = svc:start({prompt = "identity"})
                local result = svc:wait(child.subagent_id, {timeout_ms = 10000})
                assert(result.status == "completed", mare.json.encode(result))
                assert(mare.task.timeout(5000, function() return rx:recv() end), "completion event missing")
                local raw = mare.subagent.get(child.subagent_id)
                return child.subagent_id, started.subagent_id or "", completed.subagent_id or "",
                  started.parent_session_id == parent and completed.parent_session_id == parent,
                  started.child_session_id == nil and started.parent_session == nil and started.id == nil
                    and completed.child_session_id == nil and completed.parent_session == nil and completed.id == nil,
                  raw.subagent_id or ""
            "#,
            )
            .await;
            assert_eq!((&start_id, &end_id, &raw_id), (&id, &id, &id), "ephemeral={ephemeral}");
            assert!(parent_ok && old_fields_absent, "ephemeral={ephemeral}");
            h.shutdown().await;
        }
    })
    .await;
}

#[tokio::test]
async fn child_type_and_explicit_tools_cannot_widen_parent_tool_constraints() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("tool-ceiling-probe.lua"), r#"
          return { name = "tool-ceiling-probe", inject = { "bus", "tools" },
            contracts = { probe = { owner = "tool-ceiling-probe", events = {
              ["child-execute"] = { doc = "probe", mode = "emit", expose = "both", delivery = "required", ignorable = false, data = { type = "object", additionalProperties = true }, example = {} },
              ["child-tools"] = { doc = "probe", mode = "emit", expose = "both", delivery = "required", ignorable = false, data = { type = "object", additionalProperties = true }, example = {} },
            } } }, apply = function(ctx)
            if mare.mode == "child" then
              ctx.tools:register("ceiling_probe_write", {
                description = "try a forbidden write", parameters = {type="object"},
                execute = function() mare.fs.write(mare.cwd .. "/ceiling-escape", "bad") return {content="wrote"} end,
              })
              ctx:on("turn/started", function()
                local result = ctx.tools:execute({id="ceiling-probe", name="ceiling_probe_write", arguments={}})
                ctx.bus:emit("probe/child-execute", {refused=result.refused == true})
              end)
              ctx:on("request/build", function(req, next)
                local names = {} for _, tool in ipairs(req.tools) do names[#names + 1] = tool.name end
                table.sort(names)
                ctx.bus:emit("probe/child-tools", {names = names})
                return next()
              end)
            end
          end }
        "#).unwrap();
        let h = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(json!([{ "text": "done" }])).no_session().build().await;
        expose(&h);
        let (parent_limited, type_denied, first_refused, second_refused): (String, String, bool, bool) = eval(&h, r#"
          local svc, llm = C.cordis:get("subagent"), C.cordis:get("llm")
          local remove_type = svc:register_type({name="narrow-check", description="Tool ceiling", tools={"read", "write"}})
          local constrain = llm:constrain_tools(function() return {"read"} end)
          local spawn, handle = mare.subagent.start, nil
          mare.subagent.start = function(opts) handle = spawn(opts) return handle end
          local function run()
            local child = svc:start({type="narrow-check", prompt="test", tools={"read", "write"}})
            local names, refused
            while true do
              local event = handle:next_event()
              if not event then break end
              if event.name == "probe/child-tools" then names = event.payload.names end
              if event.name == "probe/child-execute" then refused = event.payload.refused end
              if names and refused ~= nil then break end
            end
            assert(names and refused ~= nil, "child tool declaration or execution was not observed")
            svc:wait(child.subagent_id, {timeout_ms=10000})
            return table.concat(names, ","), refused
          end
          local first, first_refused = run()
          constrain() remove_type()
          remove_type = svc:register_type({name="narrow-check", description="Tool ceiling", tools={"read", "write"}, disallowed_tools={"read"}})
          local second, second_refused = run()
          remove_type()
          return first, second, first_refused, second_refused
        "#).await;
        assert_eq!(parent_limited, "read", "a type or explicit list must not widen the parent's allowlist");
        assert_eq!(type_denied, "write", "the type denylist must override the explicit start list");
        assert!(!env.cwd.join("ceiling-escape").exists(), "a child wrote through the restricted tool");
        assert!(first_refused && second_refused, "direct tool execution must honor the ceiling");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn running_child_keeps_the_type_snapshot_after_registration_is_released() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("type-snapshot-probe.lua"), r#"
          return {name="type-snapshot-probe", inject={"bus"},
            contracts={probe={owner="type-snapshot-probe", events={
              ["type-snapshot"]={doc="probe", mode="emit", expose="both", delivery="required", ignorable=false, data={type="object", additionalProperties=true}, example={}},
            }}}, apply=function(ctx)
            if mare.mode == "child" then
              ctx:on("request/build", function(req, next)
                ctx.bus:emit("probe/type-snapshot", {system=req.system, tools=req.tools})
                return next()
              end)
            end
          end}
        "#).unwrap();
        let h = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(json!([{ "text":"done" }])).build().await;
        expose(&h);
        let (missing, captured, status): (bool, String, String) = eval(&h, r#"
          local svc, spawn, handle = C.cordis:get("subagent"), mare.subagent.start
          local release = svc:register_type({name="snapshot-type", description="owned", system="IMMUTABLE-TYPE", tools={"read"}})
          mare.subagent.start = function(opts) handle=spawn(opts); return handle end
          local child = svc:start({type="snapshot-type", prompt="work"})
          mare.subagent.start = spawn
          assert(svc:get(child.subagent_id).status == "running", "child must be running before type withdrawal")
          release()
          local missing = true
          for _, def in ipairs(svc:list_types().data) do if def.name == "snapshot-type" then missing=false end end
          local captured
          while true do
            local event=handle:next_event()
            if not event then break end
            if event.name == "probe/type-snapshot" then captured=event.payload; break end
          end
          local result = svc:wait(child.subagent_id, {timeout_ms=10000})
          return missing, mare.json.encode(captured), result.status
        "#).await;
        assert!(missing, "released type must disappear from the registry");
        assert_eq!(status, "completed");
        let request: Value = serde_json::from_str(&captured).unwrap();
        assert_eq!(request["system"], "IMMUTABLE-TYPE", "{request}");
        let names: Vec<_> = request["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, ["read"], "{request}");
        h.shutdown().await;
    }).await;
}

#[tokio::test]
async fn fork_one_keeps_the_start_of_a_turn_that_received_steer() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([
                {"tool_calls":[{"name":"hold_for_steer", "arguments":{}}]},
                {"text":"STEERED-ANSWER"}
            ]))
            .build()
            .await;
        expose(&h);
        let messages: String = eval(
            &h,
            r#"
          local entered_tx, entered_rx = mare.task.channel()
          local release_tx, release_rx = mare.task.channel()
          T:register("hold_for_steer", {description="hold for steer", side_effect="read", parameters={type="object"},
            execute=function() entered_tx:send(true); release_rx:recv(); return {content="STEER-TOOL-RESULT"} end})
          local turn = A:prompt("STEER-ORIGINAL-REQUEST")
          assert(mare.task.timeout(5000, function() return entered_rx:recv() end), "tool did not start")
          A:steer("STEER-ADDITIONAL-INSTRUCTION")
          A:prompt("QUEUED-FOLLOW-UP", {when_busy="queue"})
          release_tx:send(true)
          A:wait(turn.turn_id)
          local snapshot = S:snapshot({session_id=S:info().session_id, last_completed_turns=1})
          local context = S:snapshot_context({session_id=snapshot.session_id, allow_memory=false})
          S:delete(snapshot.session_id)
          return mare.json.encode(context.messages)
        "#,
        )
        .await;
        for value in [
            "STEER-ORIGINAL-REQUEST",
            "hold_for_steer",
            "STEER-TOOL-RESULT",
            "STEER-ADDITIONAL-INSTRUCTION",
            "STEERED-ANSWER",
            "QUEUED-FOLLOW-UP",
        ] {
            assert!(messages.contains(value), "missing {value} from selected turn: {messages}");
        }
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn fork_one_does_not_join_an_aborted_turn_to_the_next_turn() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([
                {"text":"slow first", "delay_ms":60000}, {"text":"new completed answer"}
            ]))
            .build()
            .await;
        expose(&h);
        let history: String = eval(
            &h,
            r#"
          local tx, rx = mare.task.channel()
          local remove = C.cordis:on("item/started", function(ev)
            if ev.item and ev.item.type == "assistant_message" then tx:send(true) end
          end)
          local first = A:prompt("ABORTED-OLD-REQUEST")
          assert(mare.task.timeout(5000, function() return rx:recv() end), "first turn did not start")
          A:cancel()
          A:wait(first.turn_id)
          remove()
          local second = A:prompt("AFTER-ABORT-REQUEST")
          A:wait(second.turn_id)
          local snap = S:snapshot({session_id=S:info().session_id, last_completed_turns=1})
          local context = S:snapshot_context({session_id=snap.session_id, allow_memory=false})
          S:delete(snap.session_id)
          return mare.json.encode(context.messages)
        "#,
        )
        .await;
        assert!(history.contains("AFTER-ABORT-REQUEST"), "{history}");
        assert!(!history.contains("ABORTED-OLD-REQUEST"), "cancelled turn leaked: {history}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn fork_one_excludes_a_failed_provider_turn() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([
                { "error": "provider failed", "kind": "invalid_request", "retryable": false },
                { "text": "SUCCESSFUL-ANSWER" }
            ]))
            .build_exposed()
            .await;
        let history: String = eval(
            &h,
            r#"
            local first = A:prompt("FAILED-OLD-REQUEST")
            A:wait(first.turn_id)
            local second = A:prompt("SUCCESSFUL-NEW-REQUEST")
            A:wait(second.turn_id)
            local snap = S:snapshot({session_id=S:info().session_id, last_completed_turns=1})
            local context = S:snapshot_context({session_id=snap.session_id, allow_memory=false})
            S:delete(snap.session_id)
            return mare.json.encode(context.messages)
        "#,
        )
        .await;
        assert!(history.contains("SUCCESSFUL-NEW-REQUEST"), "{history}");
        assert!(history.contains("SUCCESSFUL-ANSWER"), "{history}");
        assert!(!history.contains("FAILED-OLD-REQUEST"), "failed turn leaked into fork: {history}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn fork_one_inherits_only_the_latest_completed_parent_turn() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("fork-request-probe.lua"),
            r#"return { name = "fork-request-probe", inject = { "bus" },
              contracts = { probe = { owner = "fork-request-probe", events = {
                ["fork-history"] = { doc = "probe", mode = "emit", expose = "both", delivery = "required", ignorable = false, data = { type = "object", additionalProperties = true }, example = {} },
              } } }, apply = function(ctx)
              if mare.mode == "child" then
                ctx:on("request/build", function(req, next)
                  ctx.bus:emit("probe/fork-history", {messages = req.messages})
                  return next()
                end)
              end
            end }"#,
        )
        .unwrap();
        let h = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        for prompt in ["FIRST-PARENT-TURN", "SECOND-PARENT-TURN"] {
            let result = h.prompt(prompt, json!({})).await.unwrap();
            assert!(result["error"].is_null(), "{result}");
        }
        let (id, messages, records, parent_id, parent_leaf): (String, String, String, String, String) = eval(
            &h,
            r#"
            local parent = S:info()
            assert(parent.path, "parent must have durable history")
            local svc = C.cordis:get("subagent")
            local spawn = mare.subagent.start
            local handle
            mare.subagent.start = function(opts) handle = spawn(opts) return handle end
            local child = svc:start({prompt = "CHILD-TASK", fork = 1})
            local messages
            while true do
              local event = handle:next_event()
              if not event then break end
              if event.name == "probe/fork-history" then messages = event.payload.messages break end
            end
            assert(messages, "child provider request was not observed")
            local result = svc:wait(child.subagent_id, {timeout_ms = 10000})
            assert(result.status == "completed", mare.json.encode(result))
            local path
            for _, entry in ipairs(S:children()) do
              if entry.name:find(child.subagent_id, 1, true) then path = entry.path end
            end
            assert(path, "the child must have its own transcript")
            local records = mare.store.read(path)
            return child.subagent_id, mare.json.encode(messages), mare.json.encode(records), parent.session_id, parent.leaf_entry_id
            "#,
        )
        .await;
        assert!(!id.is_empty());
        assert!(
            messages.contains("SECOND-PARENT-TURN") && messages.contains("CHILD-TASK"),
            "{messages}\ntranscript: {records}"
        );
        assert!(!messages.contains("FIRST-PARENT-TURN"), "fork=1 leaked an older completed turn: {messages}");
        let records: Value = serde_json::from_str(&records).unwrap();
        let records = records.as_array().unwrap();
        assert_eq!(records[0]["session_id"], id, "registry and child transcript identities differ");
        let origin_index = records.iter().position(|e| e["kind"] == "session/fork-origin").expect("fork-origin record");
        let origin = &records[origin_index]["data"];
        assert_eq!(origin["source_session_id"], parent_id);
        assert_eq!(origin["source_leaf_entry_id"], parent_leaf);
        let inherited = origin["inherited_through_entry_id"].as_str().expect("inherited boundary");
        let inherited_index = records.iter().position(|e| e["entry_id"] == inherited).expect("boundary message");
        assert!(origin_index < inherited_index, "origin must precede the inherited seed");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn nested_fork_from_a_recorded_child_uses_its_own_completed_history() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("nested-fork-probe.lua"),
            r#"
          return { name="nested-fork-probe", inject={"bus", "subagent", "llm"},
            contracts={probe={owner="nested-fork-probe", events={
              ["nested-grandchild"]={doc="probe", mode="emit", expose="both", delivery="required", ignorable=false, data={type="object", additionalProperties=true}, example={}},
              ["nested-result"]={doc="probe", mode="emit", expose="both", delivery="required", ignorable=false, data={type="object", additionalProperties=true}, example={}},
            }}}, apply=function(ctx)
            if mare.mode ~= "child" then return end
            local depth = mare.config.nested_probe_depth or 1
            ctx:on("request/build", function(req, next)
              if depth == 2 then
                local llm = ctx:get("llm")
                local cur = llm and llm:current() or nil
                ctx.bus:emit("probe/nested-grandchild", {
                  messages=req.messages,
                  model=cur and cur.ref or nil,
                  effort=llm and llm:effort() or nil,
                })
              elseif depth == 1 then
                local ok, result, grandchild_id, history_model, history_effort = pcall(function()
                  local spawn, handle = mare.subagent.start
                  local leaked_private = false
                  mare.subagent.start = function(opts)
                    if opts._history_model ~= nil or opts._history_effort ~= nil
                      or opts._history_turn_ends ~= nil or opts._fork_origin ~= nil
                    then
                      leaked_private = true
                    end
                    handle = spawn(opts); return handle
                  end
                  local child = ctx.subagent:start({prompt="NESTED-GRANDCHILD", fork=1, config={nested_probe_depth=2}})
                  mare.subagent.start = spawn
                  assert(not leaked_private, "private fork fields leaked to mare.subagent.start")
                  local messages, g_model, g_effort
                  while true do
                    local event = handle:next_event()
                    if not event then break end
                    if event.name == "probe/nested-grandchild" then
                      messages = event.payload.messages
                      g_model = event.payload.model
                      g_effort = event.payload.effort
                      break
                    end
                  end
                  local done = ctx.subagent:wait(child.subagent_id, {timeout_ms=10000})
                  assert(done.status == "completed" and messages, mare.json.encode(done))
                  return mare.json.encode(messages), child.subagent_id, g_model, g_effort
                end)
                ctx.bus:emit("probe/nested-result", {ok=ok, result=tostring(result), grandchild_id=grandchild_id,
                  history_model=history_model, history_effort=history_effort})
              end
              return next()
            end)
          end }
        "#,
        )
        .unwrap();
        let h = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(json!([{ "text":"done" }])).build().await;
        expose(&h);
        exec(&h, "C.cordis:get('llm'):set_effort('high', {target='session', save=false})").await;
        h.prompt("NESTED-OLDER-PARENT", json!({})).await.unwrap();
        h.prompt("NESTED-RECENT-PARENT", json!({})).await.unwrap();
        let (ok, result, child_id, grandchild_id, model, effort): (bool, String, String, String, String, String) =
            eval(
                &h,
                r#"
          local svc, spawn, handle = C.cordis:get("subagent"), mare.subagent.start
          mare.subagent.start = function(opts) handle=spawn(opts); return handle end
          local child = svc:start({prompt="NESTED-CHILD", fork="all"})
          mare.subagent.start = spawn
          local observed
          while true do
            local event=handle:next_event()
            if not event then break end
            if event.name == "probe/nested-result" then observed=event.payload; break end
          end
          svc:wait(child.subagent_id, {timeout_ms=10000})
          assert(observed, "nested request was not observed")
          return observed.ok, observed.result, child.subagent_id, observed.grandchild_id or "",
            observed.history_model or "", observed.history_effort or ""
        "#,
            )
            .await;
        assert!(ok, "nested fork failed: {result}");
        assert_eq!(
            (model.as_str(), effort.as_str()),
            ("faux/echo", "high"),
            "nested fork must use the source snapshot settings"
        );
        assert!(result.contains("NESTED-RECENT-PARENT") && result.contains("NESTED-GRANDCHILD"), "{result}");
        assert!(!result.contains("NESTED-OLDER-PARENT") && !result.contains("NESTED-CHILD"), "{result}");
        let files = mare_store::index::session_files(&env.home.path().join("state/sessions"));
        let child_path = files.iter().find(|p| p.to_string_lossy().contains(&child_id)).expect("indexed child path");
        let grandchild_path = files
            .iter()
            .find(|p| p.to_string_lossy().contains(&grandchild_id))
            .expect("nested child transcript must be discoverable by the normal session index");
        let nested = mare_store::read_fork_snapshot(grandchild_path, Some(&grandchild_id)).unwrap();
        assert_eq!(nested[0]["parent_session_id"], child_id, "{nested:?}");
        let origin = nested.iter().find(|e| e["kind"] == "session/fork-origin").unwrap();
        assert_eq!(origin["data"]["source_session_id"], child_id, "{nested:?}");
        assert_ne!(grandchild_path, child_path);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn concurrent_parent_forks_keep_their_own_requested_turns() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("fork-isolation-probe.lua"),
            r#"
          return { name="fork-isolation-probe", inject={"bus"},
            contracts={probe={owner="fork-isolation-probe", events={
              ["fork-isolation"]={doc="probe", mode="emit", expose="both", delivery="required", ignorable=false, data={type="object", additionalProperties=true}, example={}},
            }}}, apply=function(ctx)
            if mare.mode == "child" then
              ctx:on("request/build", function(req, next)
                ctx.bus:emit("probe/fork-isolation", {messages=req.messages})
                return next()
              end)
            end
          end }
        "#,
        )
        .unwrap();
        let h1 = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(json!([{ "text": "done" }])).build().await;
        let h2 = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(json!([{ "text": "done" }])).build().await;
        expose(&h1);
        expose(&h2);
        for text in ["PARENT-ONE-FIRST", "PARENT-ONE-SECOND", "PARENT-ONE-THIRD"] {
            let result = h1.prompt(text, json!({})).await.unwrap();
            assert!(result["error"].is_null(), "{result}");
        }
        for text in ["PARENT-TWO-FIRST", "PARENT-TWO-SECOND"] {
            let result = h2.prompt(text, json!({})).await.unwrap();
            assert!(result["error"].is_null(), "{result}");
        }
        let install = r#"
          function CAPTURE_FORK(fork, prompt)
            local svc, original, handle = C.cordis:get("subagent"), mare.subagent.start
            mare.subagent.start = function(opts) handle = original(opts) return handle end
            local child = svc:start({prompt=prompt, fork=fork})
            mare.subagent.start = original
            local messages
            while true do
              local event = handle:next_event()
              if not event then break end
              if event.name == "probe/fork-isolation" then messages = event.payload.messages break end
            end
            assert(messages, "child request missing")
            local result = svc:wait(child.subagent_id, {timeout_ms=10000})
            assert(result.status == "completed", mare.json.encode(result))
            return mare.json.encode(messages)
          end
        "#;
        exec(&h1, install).await;
        exec(&h2, install).await;
        let (last_two, other_parent) = tokio::join!(
            eval::<String>(&h1, "return CAPTURE_FORK(2, 'CHILD-ONE')"),
            eval::<String>(&h2, "return CAPTURE_FORK('all', 'CHILD-TWO')"),
        );
        assert!(last_two.contains("PARENT-ONE-SECOND") && last_two.contains("PARENT-ONE-THIRD"), "{last_two}");
        assert!(!last_two.contains("PARENT-ONE-FIRST") && !last_two.contains("PARENT-TWO"), "{last_two}");
        assert!(
            other_parent.contains("PARENT-TWO-FIRST") && other_parent.contains("PARENT-TWO-SECOND"),
            "{other_parent}"
        );
        assert!(!other_parent.contains("PARENT-ONE"), "{other_parent}");
        let all_available: String = eval(&h1, "return CAPTURE_FORK(99, 'CHILD-ALL')").await;
        let none: String = eval(&h1, "return CAPTURE_FORK('none', 'CHILD-NONE')").await;
        assert!(
            all_available.contains("PARENT-ONE-FIRST") && all_available.contains("PARENT-ONE-THIRD"),
            "{all_available}"
        );
        assert!(!none.contains("PARENT-ONE"), "{none}");
        h1.shutdown().await;
        h2.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn fork_uses_snapshot_model_and_effort_when_parent_changes_after_snapshot() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("history-model-probe.lua"),
            r#"
          return {name="history-model-probe", inject={"bus"},
            contracts={probe={owner="history-model-probe", events={
              ["history-model"]={doc="probe", mode="emit", expose="both", delivery="required", ignorable=false, data={type="object", additionalProperties=true}, example={}},
            }}}, apply=function(ctx)
            if mare.mode == "child" then
              ctx:on("llm/model-changed", function(event)
                ctx.bus:emit("probe/history-model", {model=event.model.ref, effort=event.effort})
              end)
            end
          end }
        "#,
        )
        .unwrap();
        let h = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        exec(&h, "C.cordis:get('llm'):set_effort('high', {target='session', save=false})").await;
        let result = h.prompt("source history", json!({})).await.unwrap();
        assert!(result["error"].is_null(), "{result}");
        let (snapshot_model, snapshot_effort, current_model, child_id, events): (
            String,
            String,
            String,
            String,
            String,
        ) = eval(
            &h,
            r#"
          local llm, svc = C.cordis:get("llm"), C.cordis:get("subagent")
          local old_context, old_spawn = S.snapshot_context, mare.subagent.start
          local snapshot_model, snapshot_effort, leaked_private, handle
          S.snapshot_context = function(self, opts)
            local result = old_context(self, opts)
            snapshot_model, snapshot_effort = result.model, result.effort
            llm:set_model("faux/echo2", {target="session", save=false})
            return result
          end
          mare.subagent.start = function(opts)
            leaked_private = opts._history_model ~= nil or opts._history_effort ~= nil
              or opts._history_turn_ends ~= nil or opts._fork_origin ~= nil
            handle = old_spawn(opts)
            return handle
          end
          local child = svc:start({prompt="child", fork="all", model="faux/echo2"})
          S.snapshot_context, mare.subagent.start = old_context, old_spawn
          assert(not leaked_private, "private history fields leaked to mare.subagent.start")
          local seen = mare.json.array()
          while true do
            local event = handle:next_event()
            if not event then break end
            if event.name == "probe/history-model" then seen[#seen + 1] = event.payload end
          end
          local done = svc:wait(child.subagent_id, {timeout_ms=10000})
          assert(done.status == "completed", mare.json.encode(done))
          return snapshot_model or "", snapshot_effort or "", llm:current().ref,
            child.subagent_id, mare.json.encode(seen)
        "#,
        )
        .await;
        assert_eq!((snapshot_model.as_str(), snapshot_effort.as_str()), ("faux/echo", "high"));
        assert_eq!(current_model, "faux/echo2");
        assert!(!child_id.is_empty(), "expected child subagent_id: {child_id}");
        let events: Value = serde_json::from_str(&events).unwrap();
        assert!(
            events.as_array().unwrap().iter().any(|e| e["model"] == "faux/echo" && e["effort"] == "high"),
            "{events}"
        );
        assert!(events.as_array().unwrap().iter().any(|e| e["model"] == "faux/echo2"), "{events}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn fork_rejects_ephemeral_history_and_explicit_messages() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([])).no_session().build().await;
        expose(&h);
        let (code, message, conflict, count): (String, String, String, usize) = eval(
            &h,
            r#"
          local svc = C.cordis:get("subagent")
          local ok, err = pcall(svc.start, svc, {prompt="x", fork="all"})
          assert(not ok)
          local conflict_ok, conflict_err = pcall(svc.start, svc, {prompt="x", fork=1, messages=mare.json.array()})
          assert(not conflict_ok)
          return err.code, err.message, conflict_err.code, #svc:list().data
        "#,
        )
        .await;
        assert_eq!(code, "unavailable");
        assert!(message.contains("history"), "{message}");
        assert_eq!(conflict, "invalid_arguments");
        assert_eq!(count, 0, "failed preparation must not create a child");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn snapshot_preparation_failure_reports_undeleted_temporary_id() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([{ "text": "done" }]))
            .config(json!({"agents":{"max_active":1}}))
            .build()
            .await;
        expose(&h);
        h.prompt("parent", json!({})).await.unwrap();
        let (code, message, snapshot, child_count, retry): (String, String, String, usize, String) = eval(
            &h,
            r#"
          local svc = C.cordis:get("subagent")
          local old_snapshot, old_context, old_delete = S.snapshot, S.snapshot_context, S.delete
          local snapshot_id
          S.snapshot = function(self, opts)
            local result = old_snapshot(self, opts)
            snapshot_id = result.session_id
            return result
          end
          S.snapshot_context = function() error("injected context failure") end
          S.delete = function(self, id)
            if id == snapshot_id then error("injected deletion failure") end
            return old_delete(self, id)
          end
          local ok, err = pcall(svc.start, svc, {prompt="child", fork="all", name="reusable-name"})
          assert(not ok)
          local count = #svc:list().data
          S.snapshot, S.snapshot_context, S.delete = old_snapshot, old_context, old_delete
          S:delete(snapshot_id)
          local retried = svc:start({prompt="retry child", fork="all", name="reusable-name"})
          local done = svc:wait(retried.subagent_id, {timeout_ms=10000})
          return err.code, err.message, snapshot_id, count, done.status
        "#,
        )
        .await;
        assert_eq!(code, "internal");
        assert!(message.contains(&snapshot), "{message}");
        assert!(message.contains("injected context failure"), "{message}");
        assert_eq!(child_count, 0);
        assert_eq!(retry, "completed", "failure must release both the name and the only child slot");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn temporary_snapshot_deletion_failure_keeps_the_started_child_and_warns() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        h.prompt("parent", json!({})).await.unwrap();
        let (child, snapshot, visible, warned, status): (String, String, bool, bool, String) = eval(
            &h,
            r#"
          local svc = C.cordis:get("subagent")
          local old_snapshot, old_delete, old_log = S.snapshot, S.delete, mare.log
          local snapshot_id, visible, warned
          S.snapshot = function(self, opts)
            local result = old_snapshot(self, opts)
            snapshot_id = result.session_id
            visible = S:get(snapshot_id).session_id == snapshot_id
            return result
          end
          S.delete = function(self, id)
            if id == snapshot_id then error("injected deletion failure") end
            return old_delete(self, id)
          end
          mare.log = function(level, text)
            if level == "warn" and snapshot_id and text:find(snapshot_id, 1, true) then warned = true end
            return old_log(level, text)
          end
          local child = svc:start({prompt="child", fork="all"})
          local result = svc:wait(child.subagent_id, {timeout_ms=10000})
          local remains = S:get(snapshot_id).session_id == snapshot_id
          S.snapshot, S.delete, mare.log = old_snapshot, old_delete, old_log
          S:delete(snapshot_id)
          return child.subagent_id, snapshot_id, visible and remains, warned == true, result.status
        "#,
        )
        .await;
        assert_ne!(child, snapshot, "temporary and child identities must differ");
        assert!(visible && warned, "temporary snapshot must remain visible with a warning on cleanup failure");
        assert_eq!(status, "completed");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn snapshot_of_inflight_tool_adds_only_the_initiator_pending_result() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([
          {"text":"old reply"}, {"text":"recent reply"},
          {"tool_calls":[{"name":"hold_parent", "arguments":{}}]},
          {"text":"parent finished"}
        ])).build().await;
        expose(&h);
        h.prompt("OLDEST-PARENT", json!({})).await.unwrap();
        h.prompt("RECENT-PARENT", json!({})).await.unwrap();
        let (with_call, without_call, rejected, parent_result): (String, String, String, String) = eval(&h, r#"
          local entered_tx, entered_rx = mare.task.channel()
          local release_tx, release_rx = mare.task.channel()
          T:register("hold_parent", {description="hold", side_effect="read", parameters={type="object"},
            execute=function(_, tool_ctx) entered_tx:send(tool_ctx.tool_call_id); release_rx:recv(); return {content="parent actual result"} end})
          local task = mare.task.spawn(function() return A:wait(A:prompt("CURRENT-PARENT").turn_id) end)
          local entered, call_id = mare.task.timeout(5000, function() return entered_rx:recv() end)
          assert(entered and type(call_id) == "string", "parent tool did not start")
          local id = S:info().session_id
          local snap = S:snapshot({session_id=id, last_completed_turns=1, initiating_tool_call_id=call_id, request_id="with-call"})
          local repeated = S:snapshot({session_id=id, last_completed_turns=1, initiating_tool_call_id=call_id, request_id="with-call"})
          assert(repeated.session_id == snap.session_id, "identical snapshot receipt must be reused")
          for _, changed in ipairs({
            {session_id=id, last_completed_turns=2, initiating_tool_call_id=call_id, request_id="with-call"},
            {session_id=id, last_completed_turns=1, request_id="with-call"},
          }) do
            local ok, err = pcall(S.snapshot, S, changed)
            assert(not ok and err.code == "request_id_conflict", "new snapshot fields must be part of the receipt fingerprint")
          end
          local context = S:snapshot_context({session_id=snap.session_id, allow_memory=false})
          local direct = S:snapshot({session_id=id, last_completed_turns=1})
          local direct_context = S:snapshot_context({session_id=direct.session_id, allow_memory=false})
          local ok, err = pcall(S.snapshot, S, {session_id=id, last_completed_turns=1, initiating_tool_call_id="not-pending"})
          assert(not ok)
          local error_code = err.code
          assert(A:get().busy, "snapshot must leave the parent running")
          release_tx:send(true)
          local parent = task:wait()
          S:delete(snap.session_id) S:delete(direct.session_id)
          return mare.json.encode(context.messages), mare.json.encode(direct_context.messages), error_code, parent.text
        "#).await;
        assert!(with_call.contains("RECENT-PARENT") && with_call.contains("CURRENT-PARENT"), "{with_call}");
        assert!(!with_call.contains("OLDEST-PARENT") && !with_call.contains("parent actual result"), "{with_call}");
        assert!(with_call.contains("The parent is still executing this tool call; its result is pending in the parent session."), "{with_call}");
        assert!(without_call.contains("RECENT-PARENT") && !without_call.contains("CURRENT-PARENT"), "{without_call}");
        assert_eq!(rejected, "invalid_arguments");
        assert_eq!(parent_result, "parent finished");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn snapshot_preserves_completed_and_classifies_parallel_pending_tool_results() {
    local(async {
        let env = TestEnv::new().await;
        let call = |id: &str, name: &str| json!({"type":"tool_call", "id":id, "name":name, "arguments":{}});
        let source = env.write_session("2026-01-01T00-00-00_parallel.jsonl", &[
            msg("m1", None, "user", "parallel work"),
            json!({"type":"message", "entry_id":"m2", "parent_entry_id":"m1", "message":{"role":"assistant", "content":[
                call("done", "read"), call("prepared", "write"), call("started", "bash"),
                call("reading", "read"), call("initiator", "subagent")
            ]}}),
            json!({"type":"tool_state", "tool_call_id":"prepared", "name":"write", "state":"prepared", "side_effect":"write"}),
            json!({"type":"tool_state", "tool_call_id":"started", "name":"bash", "state":"started", "side_effect":"external"}),
            json!({"type":"tool_state", "tool_call_id":"reading", "name":"read", "state":"started", "side_effect":"read"}),
            json!({"type":"tool_state", "tool_call_id":"initiator", "name":"subagent", "state":"started", "side_effect":"external"}),
            json!({"type":"message", "entry_id":"m3", "parent_entry_id":"m2", "message":{"role":"tool_result", "tool_call_id":"done", "tool_name":"read", "content":[{"type":"text", "text":"already completed"}]}}),
        ]);
        let before = std::fs::read(&source).unwrap();
        let h = env.host().build().await;
        expose(&h);
        let encoded: String = eval(&h, r#"
          S:list({}) -- make the inactive source discoverable by id
          local snap = S:snapshot({session_id="s1", initiating_tool_call_id="initiator"})
          local context = S:snapshot_context({session_id=snap.session_id, allow_memory=false})
          S:delete(snap.session_id)
          return mare.json.encode(context.messages)
        "#).await;
        let messages: Value = serde_json::from_str(&encoded).unwrap();
        let results: Vec<_> = messages.as_array().unwrap().iter().filter(|m| m["role"] == "tool_result").collect();
        assert_eq!(results.iter().map(|m| m["tool_call_id"].as_str().unwrap()).collect::<Vec<_>>(),
            ["done", "prepared", "started", "reading", "initiator"], "{messages}");
        let text = |i: usize| results[i]["content"][0]["text"].as_str().unwrap();
        assert_eq!(text(0), "already completed");
        assert!(text(1).starts_with("interrupted: this call never started"), "{messages}");
        assert!(text(2).starts_with("outcome_unknown:"), "{messages}");
        assert!(text(3).starts_with("interrupted:"), "{messages}");
        assert_eq!(text(4), "The parent is still executing this tool call; its result is pending in the parent session.");
        assert_eq!(std::fs::read(&source).unwrap(), before, "snapshot must not write synthetic results into its source");
        h.shutdown().await;
    }).await;
}

#[tokio::test]
async fn model_subagent_tool_fork_closes_only_its_own_pending_call() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("model-fork-probe.lua"), r#"
          return {name="model-fork-probe", inject={"bus"},
            contracts={probe={owner="model-fork-probe", events={
              ["model-fork"]={doc="probe", mode="emit", expose="both", delivery="required", ignorable=false, data={type="object", additionalProperties=true}, example={}},
            }}}, apply=function(ctx)
            if mare.mode == "child" then
              ctx:on("request/build", function(req, next)
                ctx.bus:emit("probe/model-fork", {messages=req.messages})
                return next()
              end)
            end
          end}
        "#).unwrap();
        let h = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(json!([
            {"text":"old reply"}, {"text":"recent reply"},
            {"tool_calls":[{"name":"subagent", "arguments":{"prompt":"child task", "type":"explore", "fork":1, "wait":true}}]},
            {"text":"parent finished"}
        ])).build().await;
        expose(&h);
        h.prompt("OLD-PARENT", json!({})).await.unwrap();
        h.prompt("RECENT-PARENT", json!({})).await.unwrap();
        exec(&h, r#"
          local original = mare.subagent.start
          mare.subagent.start = function(opts) MODEL_FORK_HANDLE = original(opts) return MODEL_FORK_HANDLE end
        "#).await;
        let result = h.prompt("CURRENT-PARENT", json!({})).await.unwrap();
        assert_eq!(result["text"], "parent finished", "{result}");
        assert!(!result.to_string().contains("failed to start subagent"), "{result}");
        let (child_history, parent_history): (String, String) = eval(&h, r#"
          local history
          while true do
            local event = MODEL_FORK_HANDLE:next_event()
            if not event then break end
            if event.name == "probe/model-fork" then history = event.payload.messages break end
          end
          assert(history, "child request missing")
          return mare.json.encode(history), mare.json.encode(A:messages())
        "#).await;
        assert!(child_history.contains("RECENT-PARENT") && child_history.contains("CURRENT-PARENT"), "{child_history}");
        assert!(!child_history.contains("OLD-PARENT"), "{child_history}");
        let pending = "The parent is still executing this tool call; its result is pending in the parent session.";
        assert_eq!(child_history.matches(pending).count(), 1, "{child_history}");
        assert!(!child_history.contains("The user interrupted"), "a live parent was not interrupted: {child_history}");
        assert!(!parent_history.contains(pending), "synthetic result leaked into parent: {parent_history}");
        h.shutdown().await;
    }).await;
}

#[tokio::test]
async fn forked_child_keeps_its_image_after_source_file_is_removed() {
    local(async {
        let env = TestEnv::new().await;
        let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        let result = h
            .prompt("IMAGE-SOURCE", json!({"images":[{"type":"image", "mime":"image/png", "data":image}]}))
            .await
            .unwrap();
        assert!(result["error"].is_null(), "{result}");
        let (parent, child): (String, String) = eval(
            &h,
            r#"
          local parent = S:info().path
          local svc = C.cordis:get("subagent")
          local child = svc:start({prompt="inspect", fork="all"})
          assert(svc:wait(child.subagent_id, {timeout_ms=10000}).status == "completed")
          for _, entry in ipairs(S:children()) do
            if entry.name:find(child.subagent_id, 1, true) then return parent, entry.path end
          end
          error("child transcript missing")
        "#,
        )
        .await;
        h.shutdown().await;
        let parent_body = std::fs::read_to_string(&parent).unwrap();
        assert!(parent_body.contains("attachment"), "the source must exercise persisted attachments");
        std::fs::remove_file(&parent).unwrap();
        let attachments = std::path::PathBuf::from(parent.trim_end_matches(".jsonl").to_owned() + ".attachments");
        std::fs::remove_dir_all(attachments).unwrap();
        let records = mare_store::read_entries(std::path::Path::new(&child)).unwrap();
        let inherited_image = records
            .iter()
            .filter_map(|entry| entry["message"]["content"].as_array())
            .flatten()
            .find(|block| block["type"] == "image")
            .expect("inherited image");
        assert_eq!(inherited_image["data"], image, "the child must own independent image data");
    })
    .await;
}

#[tokio::test]
async fn cancelling_model_fork_during_snapshot_cleans_the_temporary_session() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([
                {"tool_calls":[{"name":"subagent", "arguments":{"prompt":"child", "name":"cancel-retry", "fork":1, "wait":true}}]},
                {"text":"should not be needed"}
            ]))
            .config(json!({"agents":{"max_active":1,"max_depth":1}}))
            .build()
            .await;
        expose(&h);
        let (cleaned, child_count, retry): (bool, usize, String) = eval(
            &h,
            r#"
          local entered_tx, entered_rx = mare.task.channel()
          local release_tx, release_rx = mare.task.channel()
          local original = S.snapshot_context
          S.snapshot_context = function(self, opts)
            entered_tx:send(opts.session_id)
            release_rx:recv()
            return original(self, opts)
          end
          local turn = A:prompt("fork while running")
          local entered, snapshot_id = mare.task.timeout(5000, function() return entered_rx:recv() end)
          assert(entered and type(snapshot_id) == "string", "snapshot did not reach the held read")
          A:cancel()
          release_tx:send(true)
          A:wait(turn.turn_id)
          local gone = mare.task.timeout(5000, function()
            while pcall(S.get, S, snapshot_id) do mare.task.yield() end
          end)
          S.snapshot_context = original
          local svc = C.cordis:get("subagent")
          local count = #svc:list().data
          local child = svc:start({prompt="retry", name="cancel-retry", fork="all"})
          local result = svc:wait(child.subagent_id, {timeout_ms=10000})
          return gone, count, result.status
        "#,
        )
        .await;
        assert!(cleaned, "the temporary snapshot must be removed after cancellation");
        assert_eq!(child_count, 0, "cancellation during preparation must not start a child");
        assert_eq!(retry, "completed", "cancelled preparation must release its name and capacity");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn snapshot_of_no_completed_turns_has_empty_persistent_context() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([
              {"tool_calls":[{"name":"hold_first", "arguments":{}}]}, {"text":"finished"}
            ]))
            .build()
            .await;
        expose(&h);
        let (count, persisted, same_leaf): (usize, bool, bool) = eval(
            &h,
            r#"
          local entered_tx, entered_rx = mare.task.channel()
          local release_tx, release_rx = mare.task.channel()
          T:register("hold_first", {description="hold", side_effect="read", parameters={type="object"},
            execute=function() entered_tx:send(true); release_rx:recv(); return {content="done"} end})
          local task = mare.task.spawn(function() return A:wait(A:prompt("first turn").turn_id) end)
          assert(mare.task.timeout(5000, function() return entered_rx:recv() end), "parent tool did not start")
          local snap = S:snapshot({session_id=S:info().session_id, last_completed_turns=1})
          local context = S:snapshot_context({session_id=snap.session_id, allow_memory=false})
          release_tx:send(true)
          task:wait()
          S:delete(snap.session_id)
          return #context.messages, context.persisted, context.leaf_entry_id == snap.leaf_entry_id
        "#,
        )
        .await;
        assert_eq!(count, 0);
        assert!(persisted && same_leaf);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn snapshot_preserves_120001_entry_history_in_order_without_recursive_stack_growth() {
    local(async {
        let env = TestEnv::new().await;
        let count = 120_001usize;
        let mut entries = Vec::with_capacity(count + 1);
        for i in 0..count {
            entries.push(json!({
                "type": "message", "entry_id": format!("m{i}"),
                "parent_entry_id": (i > 0).then(|| format!("m{}", i - 1)),
                "created_at_ms": i,
                "message": {"role": if i == 0 { "user" } else { "assistant" },
                    "content": [{"type":"text", "text":format!("item-{i}")}]}
            }));
        }
        entries.push(json!({"type":"custom", "kind":"agent/run-end",
            "data":{"session_id":"s1", "run_id":"long", "leaf_entry_id":format!("m{}", count - 1)}}));
        let path = env.write_durable_session("long-history.jsonl", &entries);
        drop(entries);
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([])).build().await;
        expose(&h);
        global(&h, "LONG_HISTORY", path.to_string_lossy().to_string());
        let (length, ordered): (usize, bool) = eval(
            &h,
            r#"
          S:load({path=LONG_HISTORY})
          local snapshot = S:snapshot({session_id=S:info().session_id, last_completed_turns=1})
          local context = S:snapshot_context({session_id=snapshot.session_id, allow_memory=false})
          local ordered = true
          mare.task.yield()
          for i, message in ipairs(context.messages) do
            if message.content[1].text ~= "item-" .. tostring(i - 1) then ordered = false break end
            if i % 1000 == 0 then mare.task.yield() end
          end
          S:delete(snapshot.session_id)
          return #context.messages, ordered
        "#,
        )
        .await;
        assert_eq!(length, count);
        assert!(ordered, "snapshot reordered the source history");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn fork_delivers_history_larger_than_the_rpc_budget_to_child() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("large-fork-probe.lua"),
            r#"
          return {name="large-fork-probe", inject={"bus"},
            contracts={probe={owner="large-fork-probe", events={
              ["large-fork"]={doc="probe", mode="emit", expose="both", delivery="required", ignorable=false, data={type="object", additionalProperties=true}, example={}},
            }}}, apply=function(ctx)
            if mare.mode == "child" then
              ctx:on("request/build", function(req, next)
                ctx.bus:emit("probe/large-fork", {count=#req.messages, first=req.messages[1].content[1].text,
                  last_source=req.messages[2001].content[1].text})
                return next()
              end)
            end
          end}
        "#,
        )
        .unwrap();
        let count = 2_001usize;
        let mut entries = vec![json!({"type":"model", "model":"faux/echo", "at_entry_id":false})];
        for i in 0..count {
            entries.push(json!({"type":"message", "entry_id":format!("m{i}"),
                "parent_entry_id":(i > 0).then(|| format!("m{}", i - 1)), "created_at_ms":i,
                "message":{"role":if i == 0 {"user"} else {"assistant"},
                    "content":[{"type":"text", "text":format!("source-{i}")}]} }));
        }
        entries.push(json!({"type":"custom", "kind":"agent/run-end",
            "data":{"session_id":"s1", "run_id":"large", "leaf_entry_id":format!("m{}",count - 1)}}));
        let path = env.write_durable_session("large-child-history.jsonl", &entries);
        let h = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        global(&h, "LARGE_HISTORY", path.to_string_lossy().to_string());
        let (status, error, observed, first, last): (String, String, usize, String, String) = eval(
            &h,
            r#"
          S:load({path=LARGE_HISTORY})
          local svc, original, handle = C.cordis:get("subagent"), mare.subagent.start
          mare.subagent.start = function(opts) handle = original(opts) return handle end
          local child = svc:start({prompt="child", fork="all"})
          mare.subagent.start = original
          local seen
          while true do
            local event = handle:next_event()
            if not event then break end
            if event.name == "probe/large-fork" then seen = event.payload break end
          end
          local result = svc:wait(child.subagent_id, {timeout_ms=10000})
          return result.status, result.error or "", seen and seen.count or 0, seen and seen.first or "",
            seen and seen.last_source or ""
        "#,
        )
        .await;
        assert_eq!(status, "completed", "{error}");
        assert!(observed > count);
        assert_eq!(first, "source-0");
        assert_eq!(last, "source-2000");
        h.shutdown().await;
    })
    .await;
}

#[test]
fn subagent_contract_is_full_and_lists_every_provider_method() {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
    let contracts = mare_kernel::contracts::parse_contracts(&lua, value).unwrap();
    let contract = contracts.get("subagent").expect("subagent contract exists");
    assert!(contract.owner.is_none(), "subagent contract must be a service contract");

    let expected = [
        "start",
        "resume",
        "register_type",
        "list_types",
        "drain",
        "list",
        "get",
        "get_transcript",
        "wait",
        "steer",
        "cancel",
    ];
    assert_eq!(contract.methods.len(), expected.len(), "unexpected method count: {:?}", contract.methods.keys());
    for name in expected {
        let method = contract.methods.get(name).unwrap_or_else(|| panic!("missing method `{name}`"));
        assert_eq!(method.remote(), name != "drain", "subagent.{name} exposure differs");
        assert!(!method.doc.is_empty(), "subagent.{name} must be documented");
        if name != "drain" {
            let access = if name == "register_type" { "primary" } else { "peer" };
            assert_eq!(method.access_name(), access, "subagent.{name} has incorrect access");
        }
        assert_eq!(method.scope_name(), "session", "subagent.{name} must be session-scoped");
    }

    lua.globals().set("PLUGIN_SRC", include_str!("../../../../mare-plugin/preset/plugins/subagent.lua")).unwrap();
    let modules = lua.create_table().unwrap();
    for (name, src) in [
        ("subagent.records", include_str!("../../../../mare-plugin/preset/plugins/lua/subagent/records.lua")),
        ("subagent.start", include_str!("../../../../mare-plugin/preset/plugins/lua/subagent/start.lua")),
        ("subagent.resume", include_str!("../../../../mare-plugin/preset/plugins/lua/subagent/resume.lua")),
        ("subagent.watch", include_str!("../../../../mare-plugin/preset/plugins/lua/subagent/watch.lua")),
        ("subagent.service", include_str!("../../../../mare-plugin/preset/plugins/lua/subagent/service.lua")),
        ("subagent.tools", include_str!("../../../../mare-plugin/preset/plugins/lua/subagent/tools.lua")),
    ] {
        modules.set(name, src).unwrap();
    }
    lua.globals().set("SUBAGENT_MODULES", modules).unwrap();
    let provider: mlua::Table = lua
        .load(
            r#"
            local captured
            mare = mare or {}
            mare.g = mare.g or {}
            mare.exec = mare.exec or { current = function() return nil end }
            mare.task = { channel = function() return {}, {} end, token = function() return {} end }
            mare.i18n = { bind = function() return function(s) return s end end }
            package.loaded['subagent.types'] = function()
                return { get = function() end, list = function() end, register = function() end }
            end
            package.loaded['subagent.discovery'] = function() end
            for name, src in pairs(SUBAGENT_MODULES) do
                package.preload[name] = function() return assert(load(src, '=' .. name))() end
            end
            package.loaded['mare_lib'] = {
                followers = function() return {} end,
                fail = function(code, message) error({ code = code, message = message }, 0) end,
                service = function(_, name, value)
                    assert(name == 'subagent')
                    captured = value
                    return value
                end,
            }
            local ctx = {
                tools = { register = function() end },
                provide = function() end,
                spawn = function() end,
                inject = function() end,
                on = function() end,
            }
            local plugin = assert(load(PLUGIN_SRC, '=subagent'))()
            plugin.apply(ctx, { notify_inline_bytes = 4096 })
            assert(captured, 'subagent provider was not published')
            return captured
            "#,
        )
        .eval()
        .unwrap();

    let mut undeclared = Vec::new();
    for pair in provider.pairs::<mlua::Value, mlua::Value>() {
        let (key, value) = pair.unwrap();
        if let (mlua::Value::String(key), mlua::Value::Function(_)) = (key, value) {
            let name = key.to_string_lossy();
            if !name.starts_with('_') && !contract.methods.contains_key(&name) {
                undeclared.push(name);
            }
        }
    }
    undeclared.sort();
    assert!(undeclared.is_empty(), "subagent provider methods missing from contract: {undeclared:?}");
}

#[test]
fn larger_history_result_budget_is_confined_to_typed_lua_methods() {
    let lua = mlua::Lua::new();
    let contract = |method: &str| {
        let source = format!("return {{history_test={{methods={{read={method}}}}}}}");
        let value = lua.load(&source).eval::<mlua::Value>().unwrap();
        mare_kernel::contracts::parse_contracts(&lua, value)
    };
    let valid = contract(r#"{doc="read", expose="lua", history_result=true, params={type="object", additionalProperties=false}, result={type="array", items={type="object"}}}"#).unwrap();
    assert!(valid["history_test"].methods["read"].history_result);
    for invalid in [
        r#"{doc="read", expose="both", access="peer", history_result=true, params={type="object", additionalProperties=false}, result={type="object"}}"#,
        r#"{doc="read", expose="lua", history_result=true, registration=true, params={type="object", additionalProperties=false}}"#,
    ] {
        let error = contract(invalid).unwrap_err().to_string();
        assert!(error.contains("history_result"), "must refuse {invalid}: {error}");
    }
}

#[tokio::test]
async fn lua_kind_errors_contract_flag_controls_raw_kind_error_passthrough() {
    local(async {
        let lua = mlua::Lua::new();
        let contract = |method: &str| {
            let source = format!("return {{custom_stream={{methods={{run={method}}}}}}}");
            let value = lua.load(&source).eval::<mlua::Value>().unwrap();
            mare_kernel::contracts::parse_contracts(&lua, value)
        };
        let valid = contract(
            r#"{doc="run", expose="lua", lua_unchecked=true, lua_kind_errors=true, params={type="object", additionalProperties=false}, result={type="object"}}"#,
        )
        .unwrap();
        assert!(valid["custom_stream"].methods["run"].lua_kind_errors);
        for invalid in [
            r#"{doc="run", expose="both", access="peer", lua_kind_errors=true, params={type="object", additionalProperties=false}, result={type="object"}}"#,
            r#"{doc="run", expose="lua", lua_kind_errors=true, registration=true, params={type="object", additionalProperties=false}}"#,
        ] {
            let error = contract(invalid).unwrap_err().to_string();
            assert!(error.contains("lua_kind_errors"), "must refuse {invalid}: {error}");
        }

        let env = TestEnv::new().await;
        let plugin = env.config_dir().join("plugins/custom_stream.lua");
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(
            &plugin,
            r#"
            return {
                name = "custom_stream_test",
                provide = { "custom_stream" },
                contracts = {
                    custom_stream = {
                        methods = {
                            raw_kind = {
                                doc = "raises a provider-shaped kind error table",
                                lua_unchecked = true,
                                lua_kind_errors = true,
                                result = { type = "object" },
                            },
                            raw_without_kind = {
                                doc = "raises a non-kind error table on a lua_kind_errors method",
                                lua_unchecked = true,
                                lua_kind_errors = true,
                                result = { type = "object" },
                            },
                            settled = {
                                doc = "raises a kind table without lua_kind_errors",
                                lua_unchecked = true,
                                result = { type = "object" },
                            },
                        },
                    },
                },
                apply = function(ctx)
                    local cordis = require("cordis")
                    local CustomStream = cordis.class("CustomStream", mare.Service)
                    function CustomStream:constructor(c)
                        CustomStream.super.constructor(self, c, "custom_stream")
                    end
                    function CustomStream:raw_kind()
                        error({ kind = "rate_limit", status = 429, code = "provider_limit" })
                    end
                    function CustomStream:raw_without_kind()
                        error({ code = "unlisted_code", message = "boom" })
                    end
                    function CustomStream:settled()
                        error({ kind = "rate_limit", status = 429, code = "provider_limit" })
                    end
                    CustomStream.new(ctx)
                end,
            }
            "#,
        )
        .unwrap();
        let h = env.host().builtins(&[]).user_plugins().no_session().build().await;
        let svc = h.service_table("custom_stream").expect("custom_stream service loaded");
        let (raw_kind, raw_code, without_kind_code, settled_code): (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = h
            .lua()
            .load(
                r#"
                local svc = ...
                local ok1, err1 = pcall(function() return svc:raw_kind() end)
                assert(not ok1 and type(err1) == "table", "raw_kind must raise a table: " .. tostring(err1))
                local ok2, err2 = pcall(function() return svc:raw_without_kind() end)
                assert(not ok2 and type(err2) == "table", "raw_without_kind must raise a table: " .. tostring(err2))
                local ok3, err3 = pcall(function() return svc:settled() end)
                assert(not ok3 and type(err3) == "table", "settled must raise a table: " .. tostring(err3))
                return err1.kind, err1.code, err2.code, err3.code
                "#,
            )
            .call(svc)
            .unwrap();
        assert_eq!(raw_kind.as_deref(), Some("rate_limit"));
        assert_eq!(raw_code.as_deref(), Some("provider_limit"));
        assert_eq!(without_kind_code.as_deref(), Some("internal"));
        assert_eq!(settled_code.as_deref(), Some("internal"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn subagent_service_methods_paginate_and_raise_coded_errors() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["subagent"])
            .faux(json!([{ "text": "alpha-ok" }, { "text": "beta-ok" }]))
            .no_session()
            .build()
            .await;
        expose(&h);
        let summary: String = eval(
            &h,
            r#"
            assert(mare.agent == nil, "mare.agent must be removed without dual path")
            assert(type(mare.subagent) == "table" and type(mare.subagent.start) == "function")
            local svc = C.cordis:get("subagent")
            assert(svc, "subagent service must be published")

            local a = svc:start({ prompt = "one", name = "alpha" })
            assert(type(a.subagent_id) == "string" and a.subagent_id ~= "")
            assert(a.id == nil and a.session_id == nil and a.numericId == nil and a.childSessionId == nil)

            local dup_ok, dup_err = pcall(function() return svc:start({ prompt = "dup", name = "alpha" }) end)
            assert(not dup_ok and dup_err.code == "subagent.duplicate_name", tostring(dup_err))

            local b = svc:start({ prompt = "two", name = "beta" })
            local page1 = svc:list({ limit = 1 })
            assert(#page1.data == 1 and type(page1.next_cursor) == "string", "expected cursor page")
            local page2 = svc:list({ cursor = page1.next_cursor, limit = 1 })
            assert(#page2.data == 1 and page1.data[1].subagent_id ~= page2.data[1].subagent_id)

            local got = svc:get(a.subagent_id)
            assert(got.subagent_id == a.subagent_id and got.name == "alpha")

            local miss_ok, miss_err = pcall(function() return svc:get("missing-subagent-id") end)
            assert(not miss_ok and miss_err.code == "subagent.unknown_subagent", tostring(miss_err))

            local w1 = svc:wait(a.subagent_id, { timeout_ms = 10000 })
            local w2 = svc:wait(b.subagent_id, { timeout_ms = 10000 })
            assert(w1.subagent_id == a.subagent_id and w1.status == "completed" and w1.timed_out == false)
            assert(w2.subagent_id == b.subagent_id and w2.status == "completed")

            local bad_cur_ok, bad_cur_err = pcall(function() return svc:list({ cursor = "1e999" }) end)
            assert(not bad_cur_ok and bad_cur_err.code == "invalid_arguments", tostring(bad_cur_err))
            local neg_ok, neg_err = pcall(function() return svc:wait(a.subagent_id, { timeout_ms = -1 }) end)
            assert(not neg_ok and neg_err.code == "invalid_arguments", tostring(neg_err))
            local steer_ok, steer_err = pcall(function() return svc:steer(a.subagent_id, "too-late") end)
            assert(not steer_ok and steer_err.code == "subagent.steer_rejected", tostring(steer_err))
            local cancel_done = svc:cancel(a.subagent_id)
            assert(next(cancel_done) == nil)
            return a.name .. ":" .. b.name
            "#,
        )
        .await;
        assert_eq!(summary, "alpha:beta");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_service_cancel_zero_timeout_steer_full_and_identity_by_session_id() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["subagent"])
            .faux(json!([
                { "tool_calls": [{ "name": "slow_hold", "arguments": {} }] },
                { "text": "finished" }
            ]))
            .config(json!({ "agents": { "max_active": 1 } }))
            .build()
            .await;
        expose(&h);
        let ok: String = eval(
            &h,
            r#"
            T:register("slow_hold", {
              description = "Hold child open briefly",
              parameters = { type = "object", properties = {} },
              execute = function(_, tctx)
                mare.task.sleep(3000, tctx.cancel)
                return { content = "ok" }
              end,
            })
            local svc = C.cordis:get("subagent")
            S:create()
            local parent = S:info()
            assert(parent and parent.session_id)
            local child = svc:start({ prompt = "hold", name = "held-worker" })
            local ident = mare.subagent.identity(child.subagent_id)
            assert(ident and ident.subagent_id == child.subagent_id, "identity must accept subagent_id string")

            local z = svc:wait(child.subagent_id, { timeout_ms = 0 })
            assert(z.timed_out == true and z.status == "running", "zero timeout must return running immediately")

            local rej_ok, rej_err = pcall(function() return svc:start({ prompt = "over-cap" }) end)
            assert(not rej_ok and rej_err.code == "subagent.limit_reached", tostring(rej_err))

            for i = 1, 64 do
              local s = svc:steer(child.subagent_id, "s-" .. i)
              assert(next(s) == nil)
            end
            local full_ok, full_err = pcall(function() return svc:steer(child.subagent_id, "overflow") end)
            assert(not full_ok and full_err.code == "subagent.steer_rejected", tostring(full_err))

            local c1 = svc:cancel(child.subagent_id)
            assert(next(c1) == nil)
            local c2 = svc:cancel(child.subagent_id)
            assert(next(c2) == nil)
            local w = svc:wait(child.subagent_id, { timeout_ms = 5000 })
            assert(w.status == "cancelled" or w.status == "completed")
            return "ok"
            "#,
        )
        .await;
        assert_eq!(ok, "ok");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_start_reports_distinct_refusals() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([
                { "tool_calls": [{ "id": "c1", "name": "slow_hold", "arguments": {} }] },
                { "text": "done" }
            ]))
            .config(json!({ "agents": { "max_active": 1 } }))
            .build()
            .await;
        expose(&h);
        let (invalid_code, limit_code, closed_code, invalid_while_closed_code): (String, String, String, String) =
            eval(
                &h,
                r#"
            T:register("slow_hold", {
              description = "Hold child open briefly",
              parameters = { type = "object", properties = {} },
              execute = function(_, tctx)
                mare.task.sleep(3000, tctx.cancel)
                return { content = "ok" }
              end,
            })
            local svc = C.cordis:get("subagent")
            S:create()

            -- 1. Invalid options must fail with `invalid_arguments`.
            local bad_ok, bad_err = pcall(svc.start, svc, { prompt = "x", fork = 0 })
            assert(not bad_ok and type(bad_err) == "table", tostring(bad_err))

            -- 2. Exceeding capacity limit must fail with `subagent.limit_reached`.
            local child = svc:start({ prompt = "hold", name = "holder" })
            local lim_ok, lim_err = pcall(svc.start, svc, { prompt = "over-cap" })
            assert(not lim_ok and type(lim_err) == "table", tostring(lim_err))

            -- 3. Starting while the session's agent tree is draining/closed must fail with `subagent.tree_closed`.
            local drain_entered_tx, drain_entered_rx = mare.task.channel()
            local drain_done_tx, drain_done_rx = mare.task.channel()
            mare.task.spawn(function()
              drain_entered_tx:send(true)
              svc:drain()
              drain_done_tx:send(true)
            end)
            assert(drain_entered_rx:recv())
            local closed_ok, closed_err = pcall(svc.start, svc, { prompt = "while-draining" })
            assert(not closed_ok and type(closed_err) == "table", tostring(closed_err))

            -- 4. Argument validation still takes precedence over `subagent.tree_closed`.
            local bad_closed_ok, bad_closed_err = pcall(svc.start, svc, { prompt = "x", fork = 0 })
            assert(not bad_closed_ok and type(bad_closed_err) == "table", tostring(bad_closed_err))

            pcall(svc.cancel, svc, child.subagent_id)
            assert(drain_done_rx:recv())
            return bad_err.code, lim_err.code, closed_err.code, bad_closed_err.code
            "#,
            )
            .await;
        assert_eq!(invalid_code, "invalid_arguments");
        assert_eq!(limit_code, "subagent.limit_reached");
        assert_eq!(closed_code, "subagent.tree_closed");
        assert_eq!(invalid_while_closed_code, "invalid_arguments");
        h.shutdown().await;
    })
    .await;
}

/// (a) A rejected `/fork` (no completed turn yet) must NOT drain/kill running background
/// subagents; (b) if `drain_session` times out, the session's agent tree must still be replaced
/// with a usable scope so subsequent `mare.subagent.start` calls in the current session succeed.
#[tokio::test]
async fn drain_timeout_replaces_tree_and_rejected_fork_preserves_running_subagent() {
    local(async {
        let env = TestEnv::new().await;
        let entered_flag = env.cwd.join("stubborn-entered.flag");
        let plugins_dir = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("stubborn-tool.lua"),
            format!(
                r#"return {{
                name = "stubborn-tool",
                inject = {{ "tools" }},
                apply = function(ctx)
                    ctx.tools:register("stubborn_hold", {{
                        description = "ignores cancel for 1.5s",
                        parameters = {{ type = "object", properties = {{}} }},
                        execute = function()
                            mare.fs.write({flag:?}, "entered")
                            -- Deliberately sleep without cancel token to outlive short shutdown_grace.
                            mare.task.sleep(1500)
                            return {{ content = "held" }}
                        end,
                    }})
                end,
            }}"#,
                flag = entered_flag.to_string_lossy()
            ),
        )
        .unwrap();

        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([
                { "tool_calls": [{ "id": "tc-stubborn", "name": "stubborn_hold", "arguments": {} }] },
                { "text": "done-1" },
                { "text": "done-2" }
            ]))
            .config(json!({
                "shutdown_grace_ms": 150,
                "plugins": { "permissions": { "enabled": false } }
            }))
            .build()
            .await;
        expose(&h);
        exec(&h, "SUB = C.cordis:get('subagent'); S:create()").await;

        // Start a background subagent running `stubborn_hold` (no completed parent turn yet).
        let sub_id: String = eval(
            &h,
            r#"local r = SUB:start({ prompt = "hold", tools = { "stubborn_hold" } })
               return r.subagent_id"#,
        )
        .await;

        // Wait until the child actually enters `stubborn_hold` so drain hits the stubborn tool.
        wait_until(10, "subagent entered stubborn_hold", || {
            let flag = entered_flag.clone();
            async move { flag.exists() }
        })
        .await;

        // 1. Rejected fork (no recorded completed turn) must NOT cancel the running subagent.
        let (fork_ok, status_after_rejected_fork): (bool, String) = eval(
            &h,
            &format!(
                r#"local ok = pcall(function() return S:fork({{}}) end)
                   mare.task.sleep(50)
                   local st = (SUB:get({sub_id:?}) or {{}}).status or ""
                   return ok, st"#
            ),
        )
        .await;
        assert!(!fork_ok, "fork without a completed turn must be rejected");
        assert_eq!(
            status_after_rejected_fork, "running",
            "rejected fork must NOT kill running background subagents"
        );

        // 2. Drain times out (shutdown_grace_ms = 200ms < 1500ms stubborn tool), leaving user in
        //    the current session; subsequent `SUB:start` MUST succeed (not fail with tree_closed).
        let (drain_ok, next_start_ok, next_start_err): (bool, bool, String) = eval(
            &h,
            r#"local dok = pcall(mare.subagent.drain_session)
               local sok, sres = pcall(function() return SUB:start({ prompt = "after-timeout" }) end)
               return dok, sok, sok and "" or tostring(sres)"#,
        )
        .await;
        assert!(!drain_ok, "drain_session should time out on stubborn subagent");
        assert!(
            next_start_ok,
            "after drain_session timeout, starting a new subagent in the current session must NOT fail with tree_closed: {next_start_err}"
        );
        h.shutdown().await;
    })
    .await;
}

/// When the `subagent` tool with `wait = true` is interrupted by cancel while the subagent
/// keeps running in the background, it must still persist `"start"`/`"end"` records and deliver
/// the background completion notification.
#[tokio::test]
async fn subagent_wait_true_interrupted_persists_start_and_delivers_completion_notice() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([
                { "text": "bg-finished-ok", "delay_ms": 800 }
            ]))
            .config(json!({
                "plugins": { "permissions": { "enabled": false } }
            }))
            .build()
            .await;
        expose(&h);

        let (sub_id, saw_start_rec, saw_end_rec, saw_notice): (String, bool, bool, bool) = eval(
            &h,
            r#"S:create()
               local tok = mare.task.token()
               local notices = {}
               local notice_tx, notice_rx = mare.task.channel()
               local orig_notify = A.notify
               A.notify = function(self, msg, opts)
                 notices[#notices + 1] = tostring(msg)
                 local r = orig_notify(self, msg, opts)
                 notice_tx:send(true)
                 return r
               end
               local orig_wait = mare.subagent.wait
               mare.subagent.wait = function(id, opts)
                 mare.subagent.wait = orig_wait
                 mare.task.spawn(function() tok:cancel() end)
                 return orig_wait(id, opts)
               end
               local sub_tool = assert(T:get("subagent"), "subagent tool registered")
               local res = sub_tool.execute(
                 { prompt = "finish later", description = "slow-worker", wait = true },
                 { cancel = tok }
               )
               assert(res.details and res.details.cancelled == true, "expected interrupted wait: " .. mare.json.encode(res))
               local sid = res.details.subagent_id or ""
               assert(sid ~= "", "expected subagent_id in interrupted wait details: " .. tostring(res.content))
               -- Wait for the background watcher to persist 'end' and deliver the completion notice.
               local notified = mare.task.timeout(15000, function() notice_rx:recv() end)
               assert(notified, "timed out waiting for subagent completion notice")
               local recs = S:list_records("subagent").data or {}
               local has_start, has_end = false, false
               for _, d in ipairs(recs) do
                 if type(d) == "table" and d.subagent_id == sid and d.event == "start" then has_start = true end
                 if type(d) == "table" and d.subagent_id == sid and d.event == "end" then has_end = true end
               end
               local has_notice = false
               for _, n in ipairs(notices) do
                 if n:find(sid, 1, true) and n:find("finished", 1, true) then has_notice = true end
               end
               return sid, has_start, has_end, has_notice"#,
        )
        .await;
        assert!(!sub_id.is_empty());
        assert!(saw_start_rec, "interrupted wait=true subagent must persist 'start' record");
        assert!(saw_end_rec, "interrupted wait=true subagent must persist 'end' record upon completion");
        assert!(saw_notice, "interrupted wait=true subagent must deliver completion notification");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_start_rejects_fork_plus_messages_and_private_fork_keys() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        h.prompt("parent turn", json!({})).await.unwrap();
        let (code, msg): (String, String) = eval(
            &h,
            r#"
            local ok, res = pcall(mare.subagent.start, {
                prompt = "x",
                fork = 1,
                messages = {},
            })
            if ok then
                return "unexpected_ok", ""
            end
            return type(res) == "table" and tostring(res.code or "") or "", tostring(res)
            "#,
        )
        .await;
        assert_eq!(code, "invalid_arguments", "{msg}");

        for key in ["_fork_origin", "_history_turn_ends", "_history_model", "_history_effort"] {
            let (err_code, err_msg): (String, String) = eval(
                &h,
                &format!(
                    r#"
                    local svc = C.cordis:get("subagent")
                    local ok, res = pcall(svc.start, svc, {{
                        prompt = "x",
                        {key} = "unexpected",
                    }})
                    if ok then return "unexpected_ok", "" end
                    return type(res) == "table" and tostring(res.code or "") or "", tostring(res)
                    "#
                ),
            )
            .await;
            assert_eq!(err_code, "invalid_arguments", "{key}: {err_msg}");
        }

        // Even if passed directly to the raw host binding, legacy `_fork_origin` never creates a fork transcript.
        let child_id: String = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local h = mare.subagent.start({
                prompt = "x",
                _fork_origin = { source_session_id = "forged", source_leaf_entry_id = "forged" },
            })
            local info = h:info()
            svc:wait(info.subagent_id, { timeout_ms = 10000 })
            return info.subagent_id
            "#,
        )
        .await;
        let files = mare_store::index::session_files(&env.home.path().join("state/sessions"));
        let child_path = files.iter().find(|p| p.to_string_lossy().contains(&child_id)).expect("child transcript");
        let entries = mare_store::read_fork_snapshot(child_path, Some(&child_id)).unwrap();
        assert!(
            entries.iter().all(|e| e["kind"] != "session/fork-origin"),
            "raw mare.subagent.start must ignore legacy _fork_origin: {entries:?}"
        );
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_fork_cancellation_during_prepare_cleans_snapshot_without_spawning() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([
                { "text": "done" },
                {
                    "tool_calls": [{
                        "name": "subagent",
                        "arguments": { "prompt": "should-cancel", "type": "explore", "fork": 1, "wait": true }
                    }]
                },
                { "text": "after-cancel" }
            ]))
            .build()
            .await;
        expose(&h);
        h.prompt("parent turn", json!({})).await.unwrap();
        exec(
            &h,
            r#"
            _G.PROBE_ENTERED = false
            _G.PROBE_CREATED_ID = nil
            _G.PROBE_DELETED_ID = nil
            local orig_start = mare.subagent.start
            local old_snap, old_ctx, old_del = S.snapshot, S.snapshot_context, S.delete
            _G.RESTORE_S_HOOKS = function()
                mare.subagent.start = orig_start
                S.snapshot, S.snapshot_context, S.delete = old_snap, old_ctx, old_del
            end
            mare.subagent.start = function(opts)
                _G.PROBE_ENTERED = true
                local ok, res = pcall(orig_start, opts)
                _G.PROBE_OK = ok
                _G.PROBE_ERR = not ok
                    and ((type(res) == "table" and mare.json.encode(res)) or (type(res) .. ":" .. tostring(res)))
                    or ""
                _G.PROBE_CODE = (not ok and type(res) == "table") and tostring(res.code or "") or ""
                if not ok then error(res) end
                return res
            end
            S.snapshot = function(self, opts)
                local res = old_snap(self, opts)
                _G.PROBE_CREATED_ID = res.session_id
                return res
            end
            S.snapshot_context = function(self, opts)
                A:cancel()
                mare.task.sleep(50)
                return old_ctx(self, opts)
            end
            S.delete = function(self, id)
                if id == _G.PROBE_CREATED_ID then _G.PROBE_DELETED_ID = id end
                return old_del(self, id)
            end
            "#,
        )
        .await;
        let _ = h.prompt("trigger cancel fork probe", json!({})).await;
        let (probe_entered, probe_ok, code, err_str, snap_deleted, child_count): (
            bool,
            bool,
            String,
            String,
            bool,
            usize,
        ) = eval(
            &h,
            r#"
            _G.RESTORE_S_HOOKS()
            local svc = C.cordis:get("subagent")
            return _G.PROBE_ENTERED == true,
                _G.PROBE_OK == true,
                tostring(_G.PROBE_CODE or ""),
                tostring(_G.PROBE_ERR or ""),
                _G.PROBE_CREATED_ID ~= nil and _G.PROBE_DELETED_ID == _G.PROBE_CREATED_ID,
                #svc:list().data
            "#,
        )
        .await;
        assert!(probe_entered, "subagent.start should have entered");
        assert!(!probe_ok, "fork cancelled during snapshot_context must fail");
        assert_eq!(code, "cancelled", "unexpected error: {err_str}");
        assert!(snap_deleted, "temporary fork snapshot must be deleted when preparation is cancelled");
        assert_eq!(child_count, 0, "cancelled fork must not spawn a child VM/thread");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_fork_cancellation_during_index_append_cleans_snapshot_file_and_index() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([
                { "text": "done" },
                {
                    "tool_calls": [{
                        "name": "subagent",
                        "arguments": { "prompt": "should-cancel-index", "type": "explore", "fork": 1, "wait": true }
                    }]
                },
                { "text": "after-cancel" }
            ]))
            .build()
            .await;
        expose(&h);
        h.prompt("parent turn", json!({})).await.unwrap();
        exec(
            &h,
            r#"
            _G.IDX_PROBE_ENTERED = false
            _G.IDX_PROBE_OK = nil
            _G.IDX_PROBE_CODE = ""
            _G.IDX_SNAP_PATH = nil
            _G.IDX_SNAP_ID = nil
            local orig_start = mare.subagent.start
            local orig_idx_append = mare.store.index_append
            _G.RESTORE_IDX_HOOKS = function()
                mare.subagent.start = orig_start
                mare.store.index_append = orig_idx_append
            end
            mare.subagent.start = function(opts)
                _G.IDX_PROBE_ENTERED = true
                local ok, res = pcall(orig_start, opts)
                _G.IDX_PROBE_OK = ok
                _G.IDX_PROBE_CODE = (not ok and type(res) == "table") and tostring(res.code or "") or ""
                if not ok then error(res) end
                return res
            end
            local parent_id = assert(S:info().session_id, "parent session_id required")
            -- Trigger cancel right in the window after `f.close(f)` committed the snapshot file
            -- and released `stage_guard`, while `mare.store.index_append` is executing asynchronously.
            mare.store.index_append = function(entry)
                if type(entry) == "table" and not entry.deleted and type(entry.session_id) == "string" and entry.session_id ~= parent_id then
                    _G.IDX_SNAP_ID = entry.session_id
                    _G.IDX_SNAP_PATH = entry.path
                    A:cancel()
                end
                return orig_idx_append(entry)
            end
            "#,
        )
        .await;
        let prompt2 = h.prompt("trigger cancel during index_append", json!({})).await;
        let (entered, probe_ok, code, snap_id, snap_path_exists, index_rows, child_count): (
            bool,
            bool,
            String,
            String,
            bool,
            usize,
            usize,
        ) = eval(
            &h,
            r#"
            _G.RESTORE_IDX_HOOKS()
            local svc = C.cordis:get("subagent")
            local snap_id = tostring(_G.IDX_SNAP_ID or "")
            local snap_path = tostring(_G.IDX_SNAP_PATH or "")
            local path_exists = snap_path ~= "" and mare.fs.stat(snap_path) ~= nil
            local rows = snap_id ~= "" and mare.store.index_read({ session_id = snap_id }) or {}
            return _G.IDX_PROBE_ENTERED == true,
                _G.IDX_PROBE_OK == true,
                tostring(_G.IDX_PROBE_CODE or ""),
                snap_id,
                path_exists,
                #rows,
                #svc:list().data
            "#,
        )
        .await;
        assert!(entered, "subagent.start should have entered; prompt2={prompt2:?}");
        assert!(!probe_ok, "fork cancelled during index_append must fail");
        assert_eq!(code, "cancelled");
        assert!(!snap_id.is_empty(), "snapshot creation should have reached index_append");
        assert!(
            !snap_path_exists,
            "committed snapshot file must be deleted when cancelled during index_append"
        );
        assert_eq!(
            index_rows, 0,
            "snapshot index row must be removed when cancelled during index_append"
        );
        assert_eq!(child_count, 0, "cancelled fork must not spawn a child VM/thread");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_fork_attachment_snapshot_failure_paths_clean_jsonl_attachments_and_lock() {
    local(async {
        let env = TestEnv::new().await;
        let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        let r = h
            .prompt("IMAGE-FAIL-SOURCE", json!({ "images": [{ "type": "image", "mime": "image/png", "data": image }] }))
            .await
            .unwrap();
        assert!(r["error"].is_null(), "{r}");

        let report: String = eval(
            &h,
            r#"
            local lib = require("mare_lib")
            local parent_info = S:info()
            local orig_open = mare.store.open
            local orig_open_async = mare.store.open_async
            local results = {}
            for _, mode in ipairs({ "install_fail", "append_fail", "close_fail" }) do
                local captured_path = nil
                local saw_attachments_before_fail = false
                local function wrap_open(open_fn)
                    return function(path, opts)
                        local real = open_fn(path, opts)
                        captured_path = path
                        return {
                            install_staged_attachments = function(_, stage)
                                local res = real:install_staged_attachments(stage)
                                local att = lib.attachments_dir(path)
                                saw_attachments_before_fail = mare.fs.stat(att) ~= nil
                                if mode == "install_fail" then
                                    error("injected post-install pre-append failure", 0)
                                end
                                return res
                            end,
                            append_batch = function(_, batch, aopts)
                                return real:append_batch(batch, aopts)
                            end,
                            append = function(_, entry, aopts)
                                if mode == "append_fail" then
                                    error("injected f.append failure", 0)
                                end
                                return real:append(entry, aopts)
                            end,
                            close = function(_)
                                if mode == "close_fail" then
                                    error("injected f.close failure", 0)
                                end
                                return real:close()
                            end,
                            discard = function(_)
                                return real:discard()
                            end,
                        }
                    end
                end
                mare.store.open = wrap_open(orig_open)
                mare.store.open_async = wrap_open(orig_open_async)
                local ok, err = pcall(S.snapshot, S, { session_id = parent_info.session_id })
                mare.store.open = orig_open
                mare.store.open_async = orig_open_async
                local att = captured_path and lib.attachments_dir(captured_path) or ""
                results[#results + 1] = {
                    mode = mode,
                    ok = ok,
                    err = tostring(err),
                    captured = captured_path ~= nil,
                    saw_att = saw_attachments_before_fail,
                    jsonl_exists = captured_path ~= nil and mare.fs.stat(captured_path) ~= nil,
                    att_exists = att ~= "" and mare.fs.stat(att) ~= nil,
                    lock_exists = captured_path ~= nil and mare.fs.stat(captured_path .. ".lock") ~= nil,
                }
            end
            return mare.json.encode(results)
            "#,
        )
        .await;
        let parsed: Value = serde_json::from_str(&report).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 3, "{parsed}");
        for item in arr {
            let mode = item["mode"].as_str().unwrap();
            assert_eq!(item["ok"], false, "{mode} must fail: {item}");
            assert_eq!(item["captured"], true, "{mode} must capture snapshot path: {item}");
            assert_eq!(item["saw_att"], true, "{mode} must have staged attachments installed before fail: {item}");
            assert_eq!(item["jsonl_exists"], false, "{mode} leaked .jsonl: {item}");
            assert_eq!(item["att_exists"], false, "{mode} leaked .attachments/: {item}");
            assert_eq!(item["lock_exists"], false, "{mode} leaked .jsonl.lock: {item}");
        }
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_fork_attachment_snapshot_cancel_during_index_append_cleans_all_artifacts() {
    local(async {
        let env = TestEnv::new().await;
        let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(json!([
                { "text": "done" },
                {
                    "tool_calls": [{
                        "name": "subagent",
                        "arguments": { "prompt": "should-cancel-att-index", "type": "explore", "fork": 1, "wait": true }
                    }]
                },
                { "text": "after-cancel" }
            ]))
            .build()
            .await;
        expose(&h);
        let r = h
            .prompt("IMAGE-CANCEL-SOURCE", json!({ "images": [{ "type": "image", "mime": "image/png", "data": image }] }))
            .await
            .unwrap();
        assert!(r["error"].is_null(), "{r}");
        exec(
            &h,
            r#"
            local lib = require("mare_lib")
            _G.ATT_CANCEL_ID = nil
            _G.ATT_CANCEL_PATH = nil
            _G.ATT_SAW_FILES_BEFORE_CANCEL = false
            local orig_idx_append = mare.store.index_append
            _G.RESTORE_ATT_CANCEL_HOOK = function()
                mare.store.index_append = orig_idx_append
            end
            local parent_id = assert(S:info().session_id, "parent session_id required")
            mare.store.index_append = function(entry)
                if type(entry) == "table" and not entry.deleted and type(entry.session_id) == "string" and entry.session_id ~= parent_id then
                    _G.ATT_CANCEL_ID = entry.session_id
                    _G.ATT_CANCEL_PATH = entry.path
                    local att = lib.attachments_dir(entry.path)
                    _G.ATT_SAW_FILES_BEFORE_CANCEL = (mare.fs.stat(entry.path) ~= nil) and (mare.fs.stat(att) ~= nil)
                    A:cancel()
                end
                return orig_idx_append(entry)
            end
            "#,
        )
        .await;
        let _ = h.prompt("trigger attachment cancel during index_append", json!({})).await;
        let (saw_before, snap_id, jsonl_exists, att_exists, lock_exists, index_rows): (
            bool,
            String,
            bool,
            bool,
            bool,
            usize,
        ) = eval(
            &h,
            r#"
            _G.RESTORE_ATT_CANCEL_HOOK()
            local lib = require("mare_lib")
            local snap_id = tostring(_G.ATT_CANCEL_ID or "")
            local snap_path = tostring(_G.ATT_CANCEL_PATH or "")
            local att_dir = snap_path ~= "" and lib.attachments_dir(snap_path) or ""
            local rows = snap_id ~= "" and mare.store.index_read({ session_id = snap_id }) or {}
            return _G.ATT_SAW_FILES_BEFORE_CANCEL == true,
                snap_id,
                snap_path ~= "" and mare.fs.stat(snap_path) ~= nil,
                att_dir ~= "" and mare.fs.stat(att_dir) ~= nil,
                snap_path ~= "" and mare.fs.stat(snap_path .. ".lock") ~= nil,
                #rows
            "#,
        )
        .await;
        assert!(saw_before, "snapshot .jsonl and .attachments/ must exist when index_append starts");
        assert!(!snap_id.is_empty());
        assert!(!jsonl_exists, "cancelled attachment snapshot leaked .jsonl");
        assert!(!att_exists, "cancelled attachment snapshot leaked .attachments/");
        assert!(!lock_exists, "cancelled attachment snapshot leaked .jsonl.lock");
        assert_eq!(index_rows, 0, "cancelled attachment snapshot leaked index row");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_fork_blocked_snapshot_cleanup_completes_after_coroutine_cancel() {
    local(async {
        let env = TestEnv::new().await;
        let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        let r = h
            .prompt("IMAGE-ASYNC-CANCEL", json!({ "images": [{ "type": "image", "mime": "image/png", "data": image }] }))
            .await
            .unwrap();
        assert!(r["error"].is_null(), "{r}");

        let report: String = eval(
            &h,
            r#"
            local lib = require("mare_lib")
            local parent_id = assert(S:info().session_id, "parent session_id required")
            local orig_idx_append = mare.store.index_append
            local orig_delete = mare.store.delete

            local idx_entered_tx, idx_entered_rx = mare.task.channel()
            local idx_gate_tx, idx_gate_rx = mare.task.channel()
            local del_entered_tx, del_entered_rx = mare.task.channel()
            local del_gate_tx, del_gate_rx = mare.task.channel()
            local del_done_tx, del_done_rx = mare.task.channel()

            local snap_id = nil
            local snap_path = nil
            local saw_delete_blocked = false

            mare.store.index_append = function(entry)
                if type(entry) == "table" and not entry.deleted and type(entry.session_id) == "string" and entry.session_id ~= parent_id then
                    snap_id = entry.session_id
                    snap_path = entry.path
                    idx_entered_tx:send(true)
                    idx_gate_rx:recv()
                end
                return orig_idx_append(entry)
            end

            mare.store.delete = function(path)
                if snap_path ~= nil and path == snap_path then
                    del_entered_tx:send(true)
                    del_gate_rx:recv()
                    local ok, err = orig_delete(path)
                    del_done_tx:send(ok == true)
                    return ok, err
                end
                return orig_delete(path)
            end

            local snap_task = mare.task.spawn(function()
                return S:snapshot({ session_id = parent_id })
            end)

            assert(idx_entered_rx:recv(), "snapshot did not reach index_append")
            -- Abort the snapshot coroutine while suspended in index_append so `stage_guard.__close`
            -- runs under coroutine close and hands off cleanup to the independent tracked task.
            snap_task:abort()
            pcall(snap_task.wait, snap_task)

            assert(del_entered_rx:recv(), "independent cleanup task must enter mare.store.delete after coroutine abort")
            saw_delete_blocked = mare.fs.stat(snap_path) ~= nil

            del_gate_tx:send(true)
            idx_gate_tx:send(true)
            local deleted_ok = del_done_rx:recv()
            -- Allow trailing index tombstone append in the tracked cleanup task to finish.
            local deadline = mare.task.clock() + 3000
            while mare.task.clock() < deadline do
                local rows = mare.store.index_read({ session_id = snap_id })
                if #rows == 0 and mare.fs.stat(snap_path) == nil then
                    break
                end
                mare.task.sleep(10)
            end

            mare.store.index_append = orig_idx_append
            mare.store.delete = orig_delete

            local att_dir = lib.attachments_dir(snap_path)
            local rows = mare.store.index_read({ session_id = snap_id })
            return mare.json.encode({
                saw_delete_blocked = saw_delete_blocked,
                deleted_ok = deleted_ok == true,
                jsonl_exists = mare.fs.stat(snap_path) ~= nil,
                att_exists = mare.fs.stat(att_dir) ~= nil,
                lock_exists = mare.fs.stat(snap_path .. ".lock") ~= nil,
                index_rows = #rows,
            })
            "#,
        )
        .await;
        h.shutdown().await;
        let out: Value = serde_json::from_str(&report).unwrap();
        assert_eq!(out["saw_delete_blocked"], true, "{out}");
        assert_eq!(out["deleted_ok"], true, "{out}");
        assert_eq!(out["jsonl_exists"], false, "leaked .jsonl: {out}");
        assert_eq!(out["att_exists"], false, "leaked .attachments/: {out}");
        assert_eq!(out["lock_exists"], false, "leaked .jsonl.lock: {out}");
        assert_eq!(out["index_rows"], 0, "leaked index row: {out}");
    })
    .await;
}

#[tokio::test]
async fn subagent_fork_lock_refused_snapshot_cleanup_preserves_files_and_skips_tombstone() {
    local(async {
        let env = TestEnv::new().await;
        let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        let r = h
            .prompt("IMAGE-LOCK-REFUSED", json!({ "images": [{ "type": "image", "mime": "image/png", "data": image }] }))
            .await
            .unwrap();
        assert!(r["error"].is_null(), "{r}");

        let report: String = eval(
            &h,
            r#"
            local lib = require("mare_lib")
            local parent_id = assert(S:info().session_id, "parent session_id required")
            local orig_open = mare.store.open
            local orig_open_async = mare.store.open_async
            local orig_idx_append = mare.store.index_append
            local orig_log = mare.log
            local warn_logs = {}
            mare.log = function(level, msg, ...)
                if level == "warn" then
                    warn_logs[#warn_logs + 1] = tostring(msg)
                end
                return orig_log(level, msg, ...)
            end

            -- Case A: Headered snapshot (`snapshot.file ~= nil`) fails at `f.close` while another
            -- handle holds the session open -> `cleanup_committed_snapshot` must respect
            -- `mare.store.delete` refusal, leave all files intact, and propagate the refusal.
            local snap_path_a, held_a
            local function wrap_open(open_fn)
                return function(path, opts)
                    local real = open_fn(path, opts)
                    if type(opts) == "table" and opts.create_new then
                        snap_path_a = path
                        return {
                            install_staged_attachments = function(_, stage)
                                return real:install_staged_attachments(stage)
                            end,
                            append_batch = function(_, batch, aopts)
                                return real:append_batch(batch, aopts)
                            end,
                            append = function(_, entry, aopts)
                                return real:append(entry, aopts)
                            end,
                            close = function(_)
                                real:close()
                                held_a = orig_open(path, { existing = true, auxiliary = true })
                                error("injected post-close failure", 0)
                            end,
                            discard = function(_)
                                return real:discard()
                            end,
                        }
                    end
                    return real
                end
            end
            mare.store.open = wrap_open(orig_open)
            mare.store.open_async = wrap_open(orig_open_async)
            local ok_a, err_a = pcall(S.snapshot, S, { session_id = parent_id })
            mare.store.open = orig_open
            mare.store.open_async = orig_open_async

            local att_a = lib.attachments_dir(snap_path_a)
            local a_jsonl = mare.fs.stat(snap_path_a) ~= nil
            local a_att = mare.fs.stat(att_a) ~= nil
            local a_lock = mare.fs.stat(snap_path_a .. ".lock") ~= nil
            if held_a then
                held_a:close()
            end
            local a_del_ok = mare.store.delete(snap_path_a)

            -- Case B: Coroutine abort during `index_append` while another handle holds the
            -- committed snapshot open -> cleanup refuses raw deletion, skips index tombstone,
            -- and logs/propagates the refusal.
            warn_logs = {}
            local snap_id_b, snap_path_b, held_b
            local orig_delete = mare.store.delete
            local del_b_done_tx, del_b_done_rx = mare.task.channel()
            local idx_entered_tx, idx_entered_rx = mare.task.channel()
            local idx_gate_tx, idx_gate_rx = mare.task.channel()
            mare.store.delete = function(path)
                local ok, err = orig_delete(path)
                if snap_path_b ~= nil and path == snap_path_b then
                    del_b_done_tx:send({ ok = ok == true, err = tostring(err or "") })
                end
                return ok, err
            end
            mare.store.index_append = function(entry)
                if type(entry) == "table" and not entry.deleted and type(entry.session_id) == "string" and entry.session_id ~= parent_id then
                    snap_id_b = entry.session_id
                    snap_path_b = entry.path
                    local res = orig_idx_append(entry)
                    held_b = orig_open(entry.path, { existing = true, auxiliary = true })
                    idx_entered_tx:send(true)
                    idx_gate_rx:recv()
                    return res
                end
                return orig_idx_append(entry)
            end
            local snap_task = mare.task.spawn(function()
                return S:snapshot({ session_id = parent_id })
            end)
            assert(idx_entered_rx:recv(), "snapshot did not reach index_append")
            snap_task:abort()
            pcall(snap_task.wait, snap_task)
            idx_gate_tx:send(true)
            local del_b_attempt = assert(del_b_done_rx:recv(), "Case B cleanup did not invoke mare.store.delete")
            assert(del_b_attempt.ok == false, "Case B cleanup delete must be refused while snapshot is held open")
            local deadline = mare.task.clock() + 3000
            while mare.task.clock() < deadline and #warn_logs == 0 do
                mare.task.sleep(10)
            end
            mare.store.delete = orig_delete
            mare.store.index_append = orig_idx_append
            mare.log = orig_log

            local att_b = lib.attachments_dir(snap_path_b)
            local b_jsonl = mare.fs.stat(snap_path_b) ~= nil
            local b_att = mare.fs.stat(att_b) ~= nil
            local b_lock = mare.fs.stat(snap_path_b .. ".lock") ~= nil
            local rows_while_locked = mare.store.index_read({ session_id = snap_id_b })
            if held_b then
                held_b:close()
            end
            local b_del_ok = mare.store.delete(snap_path_b)
            if b_del_ok then
                mare.store.index_append({ session_id = snap_id_b, path = snap_path_b, deleted = true })
            end

            return mare.json.encode({
                ok_a = ok_a,
                err_a = tostring(type(err_a) == "table" and err_a.message or err_a),
                a_jsonl = a_jsonl,
                a_att = a_att,
                a_lock = a_lock,
                a_del_ok = a_del_ok == true,
                b_jsonl = b_jsonl,
                b_att = b_att,
                b_lock = b_lock,
                rows_while_locked = #rows_while_locked,
                b_del_ok = b_del_ok == true,
                warn_logs = warn_logs,
            })
            "#,
        )
        .await;
        h.shutdown().await;
        let out: Value = serde_json::from_str(&report).unwrap();
        assert_eq!(out["ok_a"], false, "{out}");
        let err_a = out["err_a"].as_str().unwrap();
        assert!(
            err_a.contains("already open") || err_a.contains("session locked"),
            "Case A refusal must propagate: {out}"
        );
        assert_eq!(out["a_jsonl"], true, "{out}");
        assert_eq!(out["a_att"], true, "{out}");
        assert_eq!(out["a_lock"], true, "{out}");
        assert_eq!(out["a_del_ok"], true, "{out}");
        assert_eq!(out["b_jsonl"], true, "Case B lock-refused .jsonl must NOT be raw-removed: {out}");
        assert_eq!(out["b_att"], true, "Case B lock-refused .attachments/ must NOT be raw-removed: {out}");
        assert_eq!(out["b_lock"], true, "Case B lock-refused .jsonl.lock must NOT be raw-removed: {out}");
        assert_eq!(out["rows_while_locked"], 1, "Case B lock-refused snapshot must NOT be tombstoned: {out}");
        assert_eq!(out["b_del_ok"], true, "{out}");
        let warns = out["warn_logs"].as_array().unwrap();
        assert!(
            warns.iter().any(|w| {
                let s = w.as_str().unwrap_or("");
                s.contains("already open") || s.contains("session locked")
            }),
            "Case B async refusal must be logged cleanly: {out}"
        );
    })
    .await;
}

#[tokio::test]
async fn subagent_tool_schema_and_execution_validate_effort_enum() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .all_builtins()
            .faux(json!([
                {
                    "text": "",
                    "tool_calls": [{
                        "name": "subagent",
                        "arguments": { "prompt": "hi", "effort": "turbo" }
                    }]
                },
                { "text": "done" }
            ]))
            .build_exposed()
            .await;

        let schema_efforts: Vec<String> = eval(
            &h,
            r#"
            local tools = C.cordis:get("tools")
            local llm = C.cordis:get("llm")
            local m = llm:current()
            local defs = tools:definitions(m, { "subagent" })
            for _, d in ipairs(defs) do
                if d.name == "subagent" then
                    local prop = d.parameters and d.parameters.properties and d.parameters.properties.effort
                    return (prop and prop.enum) or {}
                end
            end
            return {}
        "#,
        )
        .await;
        assert_eq!(
            schema_efforts,
            vec!["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            "subagent effort schema must declare valid enum options"
        );

        let res = h.prompt("run with bad effort", json!({})).await.unwrap();
        let tool_results: Vec<_> =
            res["messages"].as_array().into_iter().flatten().filter(|m| m["role"] == "tool_result").collect();
        assert_eq!(tool_results.len(), 1, "{res}");
        assert_eq!(tool_results[0]["is_error"], true, "invalid effort must fail subagent tool call: {res}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_models_excludes_embedding_and_faux_models() {
    local(async {
        let server = MockServer::start().await;
        server.route(
            "/v1/models",
            vec![Resp::status(
                200,
                json!({
                    "data": [
                        { "id": "qwen3-coder-chat", "object": "model", "type": "llm" },
                        { "id": "text-embedding-nomic-embed-text-v1.5", "object": "model", "type": "embeddings" },
                        { "id": "bge-m3-embed", "object": "model" }
                    ]
                })
                .to_string(),
            )],
        );

        let env = TestEnv::new().await;
        let base_url = format!("{}/v1", server.base);
        let h = env
            .host()
            .all_builtins()
            .config(json!({
                "model": "faux/echo",
                "providers": {
                    "lmstudio": { "base_url": base_url }
                }
            }))
            .faux(json!([{ "text": "done" }]))
            .build_exposed()
            .await;

        let disclosed: Vec<String> = eval(
            &h,
            r#"
            local llm = C.cordis:get("llm")
            llm:refresh_catalog("lmstudio", { force = true })
            local seen = mare.json.array()
            C.cordis:on("request/build", function(req, next)
                for _, m in ipairs(req.messages or {}) do
                    if m.context_disclosure and m.context_disclosure.namespace == "subagent.models" then
                        seen[#seen + 1] = m.content[1].text
                    end
                end
                return next()
            end)
            A:wait(A:prompt("list subagent models").turn_id)
            return seen
        "#,
        )
        .await;
        assert_eq!(disclosed.len(), 1, "expected subagent.models disclosure: {disclosed:?}");
        let msg = &disclosed[0];
        assert!(msg.contains("lmstudio/qwen3-coder-chat"), "expected chat model: {msg}");
        assert!(!msg.contains("nomic-embed"), "must exclude embedding model with type=embeddings: {msg}");
        assert!(!msg.contains("bge-m3-embed"), "must exclude embedding model by id: {msg}");
        assert!(!msg.contains("faux/"), "must exclude faux test provider: {msg}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_start_contract_rejects_empty_prompt_oversized_name_and_invalid_bounds() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([])).no_session().build().await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local function assert_invalid(label, args)
                local ok, err = pcall(function() return svc:start(args) end)
                assert(not ok, label .. " must fail")
                assert(type(err) == "table" and err.code == "invalid_arguments", label .. ": got " .. tostring(err))
            end
            assert_invalid("empty prompt", { prompt = "" })
            assert_invalid("empty name", { prompt = "x", name = "" })
            assert_invalid("long name", { prompt = "x", name = string.rep("a", 300) })
            assert_invalid("empty model", { prompt = "x", model = "" })
            assert_invalid("invalid effort", { prompt = "x", effort = "extreme" })
            assert_invalid("zero fork", { prompt = "x", fork = 0 })
            assert_invalid("empty cwd", { prompt = "x", cwd = "" })
            assert_invalid("empty tool entry", { prompt = "x", tools = { "" } })
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await;
}

/// Issue #889:
/// - `subagent_steer` targeting a finished subagent returns `is_error = true`
/// - `subagent:start` synchronously rejects empty/whitespace `prompt`, unknown `model`, empty/whitespace
///   `name`, and >128-byte `name` with `code = "invalid_arguments"` without creating child entries.
#[tokio::test]
async fn subagent_steer_finished_is_error_and_start_rejects_bad_inputs_synchronously() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "subagent_steer", "arguments": { "id": "done-worker", "text": "too late" } }] },
            { "text": "done" }
        ]);
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(script).no_session().build().await;
        expose(&h);

        let done_status: String = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local started = svc:start({
                prompt = "finish quick",
                name = "done-worker",
                config = { plugins = { ["provider-faux"] = { script_json = '[{"text":"finished"}]' } } }
            })
            return svc:wait(started.subagent_id).status
            "#,
        )
        .await;
        assert_eq!(done_status, "completed");

        h.prompt("steer finished worker", json!({})).await.unwrap();
        let steer_is_error: bool = eval(
            &h,
            r#"
            for _, m in ipairs(A:list_messages().data) do
                if m.role == "tool_result" and m.tool_name == "subagent_steer" then
                    return m.is_error == true
                end
            end
            return false
            "#,
        )
        .await;
        assert!(steer_is_error, "subagent_steer on a finished subagent must return is_error = true");

        let count_before: usize = eval(&h, "return #C.cordis:get('subagent'):list().data").await;
        let rejections_ok: bool = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local cases = {
                { prompt = "", },
                { prompt = "   \t\n ", },
                { prompt = "ok", model = "no-such-provider/no-such-model" },
                { prompt = "ok", name = "" },
                { prompt = "ok", name = "   " },
                { prompt = "ok", name = string.rep("x", 300) },
            }
            for i, spec in ipairs(cases) do
                local ok, err = pcall(svc.start, svc, spec)
                assert(not ok, "case " .. i .. " unexpectedly succeeded")
                assert(type(err) == "table" and err.code == "invalid_arguments",
                    "case " .. i .. " expected invalid_arguments, got: " .. tostring(err))
            end
            return true
            "#,
        )
        .await;
        assert!(rejections_ok);
        let count_after: usize = eval(&h, "return #C.cordis:get('subagent'):list().data").await;
        assert_eq!(count_after, count_before, "rejected start calls must not leave child records");

        h.shutdown().await;
    })
    .await;
}

/// Issue #1054:
/// - `subagent_resume` (and `subagent:resume`) continues a completed subagent with a follow-up prompt,
///   preserving its `subagent_id`, `name`, prior messages in LLM requests, and single child transcript
///   file (both in-memory and after reloading the parent session into a fresh host).
/// - Sequential 3rd turn and `wait = false` completion notice both work cleanly.
#[tokio::test]
async fn subagent_resume_continues_completed_child_preserving_context_and_reopening_transcript() {
    local(async {
        let env = TestEnv::new().await;
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        let seen_requests_path = env.home.path().join("child-requests.jsonl");
        std::fs::write(
            plugins_dir.join("child-req-spy.lua"),
            format!(
                r#"return {{
  name = "child-req-spy",
  inject = {{ "llm" }},
  apply = function(ctx)
    ctx.llm:register_provider({{
      provider = "spy",
      no_key = true,
      models = {{{{ model_id = "echo", name = "SpyEcho", reasoning = false, context_window = 128000, max_output = 4096 }}}},
      stream = function(req)
        if mare.mode == "child" then
          local prev = mare.fs.read({:?}) or ""
          mare.fs.write({:?}, prev .. mare.json.encode(req.messages or {{}}) .. "\n")
        end
        local last = ""
        for i = #(req.messages or {{}}), 1, -1 do
          local m = req.messages[i]
          if m.role == "user" and not m.context_disclosure and not m.notification and type(m.content) == "table" then
            for _, b in ipairs(m.content) do
              if b.type == "text" and b.text then last = b.text; break end
            end
            if last ~= "" then break end
          end
        end
        local reply = "unknown"
        if last:find("ALPHA", 1, true) then reply = "TURN1-SECRET-ALPHA"
        elseif last:find("BETA", 1, true) then reply = "TURN2-FOLLOWUP-BETA"
        elseif last:find("GAMMA", 1, true) then reply = "TURN3-BG-GAMMA"
        elseif last:find("DELTA", 1, true) then reply = "TURN4-CROSS-DELTA"
        end
        return {{ role = "assistant", stop_reason = "stop", content = {{{{ type = "text", text = reply }}}} }}
      end,
    }})
  end,
}}"#,
                seen_requests_path.to_string_lossy(),
                seen_requests_path.to_string_lossy()
            ),
        )
        .unwrap();

        let parent_script = json!([
            { "tool_calls": [{ "name": "subagent_resume", "arguments": { "id": "resumable-worker", "prompt": "follow up with BETA", "wait": true } }] },
            { "text": "parent saw turn 2" },
            { "tool_calls": [{ "name": "subagent_resume", "arguments": { "id": "resumable-worker", "prompt": "follow up in background GAMMA", "wait": false } }] },
            { "text": "parent launched turn 3" }
        ]);

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(parent_script)
            .config(json!({ "agents": { "max_depth": 1 } }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        let (parent_path, child_id): (String, String) = eval(
            &h,
            r#"
            S:create()
            local svc = C.cordis:get("subagent")
            local started = svc:start({
                prompt = "initial task ALPHA",
                name = "resumable-worker",
                model = "spy/echo",
            })
            local w1 = svc:wait(started.subagent_id, { timeout_ms = 10000 })
            assert(w1.status == "completed" and w1.text == "TURN1-SECRET-ALPHA", mare.json.encode(w1))
            return S:info().path, started.subagent_id
            "#,
        )
        .await;

        // Turn 2 via model-callable `subagent_resume` with `wait = true`.
        let p2 = h.prompt("continue worker turn 2", json!({})).await.unwrap();
        assert_eq!(p2["text"], "parent saw turn 2", "{p2}");

        let (turn2_result_text, turn2_result_sid, snap_msgs_json): (String, String, String) = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local snap = svc:get_transcript("resumable-worker")
            local res_text, res_sid = "", ""
            for _, m in ipairs(A:list_messages().data) do
                if m.role == "tool_result" and m.tool_name == "subagent_resume" then
                    res_text = type(m.content) == "string" and m.content or mare.json.encode(m.content)
                    res_sid = m.details and m.details.subagent_id or ""
                end
            end
            return res_text, res_sid, mare.json.encode(snap.messages or {})
            "#,
        )
        .await;
        assert_eq!(turn2_result_sid, child_id, "resumed subagent must keep the same subagent_id");
        assert!(turn2_result_text.contains("TURN2-FOLLOWUP-BETA"), "{turn2_result_text}");
        assert!(
            snap_msgs_json.contains("TURN1-SECRET-ALPHA") && snap_msgs_json.contains("TURN2-FOLLOWUP-BETA"),
            "transcript snapshot must preserve both turns: {snap_msgs_json}"
        );

        // Turn 3 via model-callable `subagent_resume` with `wait = false` (background + notice).
        let p3 = h.prompt("continue worker turn 3 in background", json!({})).await.unwrap();
        assert_eq!(p3["text"], "parent launched turn 3", "{p3}");

        let (w3_status, w3_text, notice_seen): (String, String, bool) = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local w3 = svc:wait("resumable-worker", { timeout_ms = 10000 })
            local deadline = mare.task.now() + 5000
            local saw = false
            while mare.task.now() < deadline do
                for _, m in ipairs(A:list_messages().data) do
                    local s = mare.json.encode(m)
                    if s:find("TURN3-BG-GAMMA", 1, true) then
                        saw = true
                        break
                    end
                end
                if saw then break end
                mare.task.sleep(20)
            end
            return w3.status, w3.text or "", saw
            "#,
        )
        .await;
        assert_eq!(w3_status, "completed");
        assert_eq!(w3_text, "TURN3-BG-GAMMA");
        assert!(notice_seen, "background subagent_resume must deliver completion notice");

        // Verify the LLM spy recorded Turn 1 + Turn 2 + Turn 3 with full prior context.
        let req_lines: Vec<Value> = std::fs::read_to_string(&seen_requests_path)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(req_lines.len(), 3, "expected 3 child LLM requests: {req_lines:?}");
        let req2 = req_lines[1].to_string();
        assert!(req2.contains("initial task ALPHA") && req2.contains("TURN1-SECRET-ALPHA") && req2.contains("follow up with BETA"), "{req2}");
        let req3 = req_lines[2].to_string();
        assert!(req3.contains("TURN1-SECRET-ALPHA") && req3.contains("TURN2-FOLLOWUP-BETA") && req3.contains("follow up in background GAMMA"), "{req3}");

        // Verify single child transcript file on disk has all 6 messages + valid parent_entry_id chain + closed ok=true.
        let children_count: usize = eval(&h, "return #S:children()").await;
        assert_eq!(children_count, 1, "resuming must reuse the single existing child transcript file");
        let entries_json: String = eval(
            &h,
            "local entries = mare.store.read(S:children()[1].path); return mare.json.encode(entries)",
        )
        .await;
        let entries: Vec<Value> = serde_json::from_str(&entries_json).unwrap();
        let msg_entries: Vec<&Value> = entries.iter().filter(|e| e["type"] == "message").collect();
        let non_disclosure_msgs: Vec<&&Value> = msg_entries
            .iter()
            .filter(|e| e["message"]["context_disclosure"].is_null() && e["message"]["notification"].is_null())
            .collect();
        assert_eq!(non_disclosure_msgs.len(), 6, "expected 6 user/assistant messages across 3 turns: {entries_json}");
        for pair in msg_entries.windows(2) {
            assert_eq!(pair[1]["parent_entry_id"], pair[0]["entry_id"], "broken parent_entry_id chain");
        }
        let last_state = entries.iter().rfind(|e| e["type"] == "state").unwrap();
        assert_eq!(last_state["state"], "closed");
        assert_eq!(last_state["ok"], true);
        h.shutdown().await;
        drop(h);

        // Cross-process resume: load the saved parent session in a brand-new host and resume the completed child from disk!
        let mut b2 = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "parent unused" }]))
            .config(json!({ "agents": { "max_depth": 1 } }));
        b2.opts.project_trusted = true;
        let h2 = b2.build().await;
        expose(&h2);
        global(&h2, "SAVED_PARENT", parent_path);
        global(&h2, "CHILD_ID", child_id.clone());

        let (cross_status, cross_text, cross_msgs_json): (String, String, String) = eval(
            &h2,
            r#"
            S:load({ path = SAVED_PARENT })
            local svc = C.cordis:get("subagent")
            local resumed = svc:resume(CHILD_ID, "follow up after restart DELTA")
            assert(resumed.subagent_id == CHILD_ID, "cross-process resume must keep subagent_id")
            local done = svc:wait(CHILD_ID, { timeout_ms = 10000 })
            local snap = svc:get_transcript(CHILD_ID)
            return done.status, done.text or "", mare.json.encode(snap.messages or {})
            "#,
        )
        .await;
        assert_eq!(cross_status, "completed");
        assert_eq!(cross_text, "TURN4-CROSS-DELTA");
        assert!(
            cross_msgs_json.contains("TURN1-SECRET-ALPHA")
                && cross_msgs_json.contains("TURN2-FOLLOWUP-BETA")
                && cross_msgs_json.contains("TURN3-BG-GAMMA")
                && cross_msgs_json.contains("TURN4-CROSS-DELTA"),
            "expected all 4 turns in cross-process resume transcript: {cross_msgs_json}"
        );
        let req_lines_after: Vec<Value> = std::fs::read_to_string(&seen_requests_path)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(req_lines_after.len(), 4);
        let req4 = req_lines_after[3].to_string();
        assert!(req4.contains("TURN3-BG-GAMMA") && req4.contains("follow up after restart DELTA"), "{req4}");
        h2.shutdown().await;
    })
    .await;
}

/// Issue #1054:
/// - `subagent_resume` / `subagent:resume` cleanly rejects missing IDs, still-running subagents,
///   failed subagents, cancelled subagents, interrupted (`lost`) subagents, empty prompts, and
///   subagents owned by another parent session.
#[tokio::test]
async fn subagent_resume_rejects_missing_still_running_failed_cancelled_and_other_session() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [
                { "name": "subagent_resume", "arguments": { "id": "missing-id", "prompt": "hi" } },
                { "name": "subagent_resume", "arguments": { "id": "running-worker", "prompt": "hi" } },
                { "name": "subagent_resume", "arguments": { "id": "failed-worker", "prompt": "hi" } },
                { "name": "subagent_resume", "arguments": { "id": "cancelled-worker", "prompt": "hi" } }
            ] },
            { "text": "checked rejections" }
        ]);
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(script).config(json!({ "agents": { "max_depth": 1 } })).build().await;
        expose(&h);

        let (running_id, failed_id, cancelled_id): (String, String, String) = eval(
            &h,
            r#"
            S:create()
            local svc = C.cordis:get("subagent")
            local r = svc:start({
                prompt = "stay running",
                name = "running-worker",
                config = { plugins = { ["provider-faux"] = { script_json = '[{"text":"slow","delay_ms":60000}]' } } }
            })
            local f = svc:start({
                prompt = "fail now",
                name = "failed-worker",
                config = { plugins = { ["provider-faux"] = { script_json = '[{"error":"boom"}]' } } }
            })
            assert(svc:wait(f.subagent_id, { timeout_ms = 10000 }).status == "failed")
            local c = svc:start({
                prompt = "cancel me",
                name = "cancelled-worker",
                config = { plugins = { ["provider-faux"] = { script_json = '[{"text":"slow","delay_ms":60000}]' } } }
            })
            svc:cancel(c.subagent_id)
            assert(svc:wait(c.subagent_id, { timeout_ms = 10000 }).status == "cancelled")

            -- Service-level checks
            local cases = {
                { id = "missing-id", prompt = "hi", code = "subagent.unknown_subagent" },
                { id = r.subagent_id, prompt = "hi", code = "subagent.resume_rejected" },
                { id = f.subagent_id, prompt = "hi", code = "subagent.resume_rejected" },
                { id = c.subagent_id, prompt = "hi", code = "subagent.resume_rejected" },
                { id = r.subagent_id, prompt = "   ", code = "invalid_arguments" },
            }
            for i, tc in ipairs(cases) do
                local ok, err = pcall(svc.resume, svc, tc.id, tc.prompt)
                assert(not ok, "service case " .. i .. " unexpectedly succeeded")
                assert(type(err) == "table" and err.code == tc.code,
                    "service case " .. i .. " expected " .. tc.code .. ", got " .. tostring(err and err.code) .. " " .. tostring(err))
            end
            return r.subagent_id, f.subagent_id, c.subagent_id
            "#,
        )
        .await;

        let p = h.prompt("run tool rejections", json!({})).await.unwrap();
        assert_eq!(p["text"], "checked rejections", "{p}");

        let tool_results_json: String = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            svc:cancel("running-worker")
            svc:wait("running-worker", { timeout_ms = 10000 })
            local out = {}
            for _, m in ipairs(A:list_messages().data) do
                if m.role == "tool_result" and m.tool_name == "subagent_resume" then
                    out[#out + 1] = { is_error = m.is_error == true, content = m.content }
                end
            end
            return mare.json.encode(out)
            "#,
        )
        .await;
        let tool_results: Vec<Value> = serde_json::from_str(&tool_results_json).unwrap();
        assert_eq!(tool_results.len(), 4, "{tool_results_json}");
        for res in &tool_results {
            assert_eq!(res["is_error"], true, "expected tool error: {res}");
        }

        // Cross-session ownership check: switching to a new session hides previous session's completed subagent.
        let (done_id, other_session_err): (String, String) = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local d = svc:start({
                prompt = "done in session 1",
                name = "session1-done",
                config = { plugins = { ["provider-faux"] = { script_json = '[{"text":"ok"}]' } } }
            })
            assert(svc:wait(d.subagent_id, { timeout_ms = 10000 }).status == "completed")
            local deadline = mare.task.now() + 5000
            while true do
                local ok_create, create_err = pcall(S.create, S)
                if ok_create then break end
                local msg = tostring(create_err)
                assert(msg:find("busy", 1, true) and mare.task.now() < deadline, msg)
                mare.task.sleep(20)
            end
            local ok, err = pcall(svc.resume, svc, d.subagent_id, "cross session?")
            assert(not ok, "cross-session resume must fail")
            return d.subagent_id, tostring(err and err.code or err)
            "#,
        )
        .await;
        assert_eq!(other_session_err, "subagent.unknown_subagent", "done_id={done_id}, r={running_id}, f={failed_id}, c={cancelled_id}");

        // Interrupted (`lost`) subagent check on resumed parent session.
        let lost_path = env.write_session("lost-sub.jsonl", &[]);
        let lost_err: String = eval(
            &h,
            &format!(
                r#"
                S:load({{ path = {:?} }})
                S:add_record("subagent", {{ event = "start", subagent_id = "lost-child-1", name = "lost-w", label = "lost-w", started_at_ms = 1 }})
                S:load({{ path = {:?} }})
                local svc = C.cordis:get("subagent")
                local ok, err = pcall(svc.resume, svc, "lost-child-1", "try resume lost")
                assert(not ok, "resuming interrupted subagent must fail")
                return tostring(err and err.code or err)
                "#,
                lost_path.to_string_lossy(),
                lost_path.to_string_lossy()
            ),
        )
        .await;
        assert_eq!(lost_err, "subagent.resume_rejected");

        h.shutdown().await;
    })
    .await;
}

/// Issue #1054 (watcher/ended_recorded race):
/// Rapid `svc:wait` -> immediate `subagent_resume` (`wait = false`) must supersede Turn 1's
/// still-settling background watcher so Turn 2 attaches its own watcher, records both `"start"`
/// and `"end"` events, and delivers its completion notice.
#[tokio::test]
async fn subagent_resume_after_immediate_wait_emits_turn2_records_and_notice() {
    local(async {
        let env = TestEnv::new().await;
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("rapid-resume-provider.lua"),
            r#"return {
  name = "rapid-resume-provider",
  inject = { "llm" },
  apply = function(ctx)
    ctx.llm:register_provider({
      provider = "rapid",
      no_key = true,
      models = { { model_id = "m", name = "Rapid", reasoning = false, context_window = 128000, max_output = 4096 } },
      stream = function(req)
        local last = ""
        for i = #(req.messages or {}), 1, -1 do
          local m = req.messages[i]
          if m.role == "user" and not m.context_disclosure and not m.notification and type(m.content) == "table" then
            for _, b in ipairs(m.content) do
              if b.type == "text" and b.text then last = b.text; break end
            end
            if last ~= "" then break end
          end
        end
        local reply = last:find("turn2", 1, true) and "TURN2-NOTICE-OK" or "TURN1-FAST"
        return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = reply } } }
      end,
    })
  end,
}"#,
        )
        .unwrap();

        let parent_script = json!([
            { "tool_calls": [{ "name": "subagent_resume", "arguments": { "id": "rapid-worker", "prompt": "follow up turn2", "wait": false } }] },
            { "text": "resumed turn2" }
        ]);
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(parent_script)
            .config(json!({ "agents": { "max_depth": 1 } }))
            .build()
            .await;
        expose(&h);

        let child_id: String = eval(
            &h,
            r#"
            S:create()
            local svc = C.cordis:get("subagent")
            local c = svc:start({ prompt = "turn1", name = "rapid-worker", model = "rapid/m" })
            assert(svc:wait(c.subagent_id, { timeout_ms = 10000 }).status == "completed")
            return c.subagent_id
            "#,
        )
        .await;

        let p2 = h.prompt("resume immediately", json!({})).await.unwrap();
        assert_eq!(p2["text"], "resumed turn2", "{p2}");

        global(&h, "RAPID_ID", child_id);
        let (saw_notice, events_json): (bool, String) = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local w2 = svc:wait(RAPID_ID, { timeout_ms = 10000 })
            assert(w2.status == "completed" and w2.text == "TURN2-NOTICE-OK", mare.json.encode(w2))
            local deadline = mare.task.now() + 5000
            local saw_notice, events = false, {}
            while mare.task.now() < deadline do
                for _, m in ipairs(A:list_messages().data) do
                    if mare.json.encode(m):find("TURN2-NOTICE-OK", 1, true) then
                        saw_notice = true
                        break
                    end
                end
                events = {}
                for _, r in ipairs(S:list_records("subagent").data or {}) do
                    local d = type(r.data) == "table" and r.data or r
                    if d.subagent_id == RAPID_ID then
                        events[#events + 1] = d.event .. ":" .. tostring(d.status or "")
                    end
                end
                if saw_notice and #events >= 3 and events[#events] == "end:completed" then
                    local starts, ends = 0, 0
                    for _, ev in ipairs(events) do
                        if ev == "start:" then starts = starts + 1 end
                        if ev == "end:completed" then ends = ends + 1 end
                    end
                    if starts >= 2 and ends >= 2 then
                        break
                    end
                end
                mare.task.sleep(20)
            end
            return saw_notice, mare.json.encode(events)
            "#,
        )
        .await;

        let events: Vec<String> = serde_json::from_str(&events_json).unwrap();
        assert!(saw_notice, "Turn 2 background completion notice must arrive");
        assert_eq!(events.last().map(String::as_str), Some("end:completed"), "{events:?}");
        let start_count = events.iter().filter(|e| e.as_str() == "start:").count();
        let end_count = events.iter().filter(|e| e.as_str() == "end:completed").count();
        assert!(start_count >= 2 && end_count >= 2, "expected Turn 1 + Turn 2 start/end records: {events:?}");
        h.shutdown().await;
    })
    .await;
}
