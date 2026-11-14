//! The request each provider builds, and the stream it reads back.

use super::*;

async fn replay(model: &str, prefix: &str, fixture_name: &str, cache_write: i64, path: &str, markers: &[&str]) {
    let mut env = TestEnv::new().await;
    let server = MockServer::start().await;
    server.route(prefix, vec![Resp::sse(fixture(fixture_name))]);
    let h = provider_host(&mut env, &server, json!({})).await;
    let msg = stream(&h, model).await;
    assert_fixture_message(model, &msg, cache_write);
    let req = server.requests().pop().expect("request recorded");
    assert!(req.path.starts_with(path), "{model}: path {}", req.path);
    for m in markers {
        assert!(req.body.contains(m), "{model}: request body lacks {m}: {}", req.body);
    }
    h.shutdown().await;
}

#[tokio::test]
async fn openai_responses_stream_and_request_shape() {
    local(replay(
        "openai/gpt-6.1-terra",
        "/openai",
        "openai-responses.sse",
        0,
        "/openai/responses",
        &["\"instructions\":\"SYSTEM-PROMPT\"", "function_call_output", "FILE-A-CONTENT"],
    ))
    .await
}

#[tokio::test]
async fn anthropic_stream_and_request_shape_with_cache_markers() {
    local(replay(
        "anthropic/claude-sonnet-5-5",
        "/anthropic",
        "anthropic.sse",
        5,
        "/anthropic/v1/messages",
        &["cache_control", "tool_result", "FILE-A-CONTENT"],
    ))
    .await
}

#[tokio::test]
async fn openai_compat_stream_and_request_shape() {
    local(replay(
        "deepseek/deepseek-reasoner",
        "/compat",
        "openai-compat.sse",
        0,
        "/compat/chat/completions",
        &["stream_options", "\"role\":\"tool\"", "FILE-A-CONTENT"],
    ))
    .await
}

#[tokio::test]
async fn google_stream_and_request_shape() {
    local(replay(
        "google/gemini-2.5-pro",
        "/google",
        "google.sse",
        0,
        "/google/models/gemini-2.5-pro:streamGenerateContent",
        &["functionResponse", "systemInstruction", "FILE-A-CONTENT"],
    ))
    .await
}

#[tokio::test]
async fn agent_request_carries_system_prompt_and_ordered_tool_schemas() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "model": "anthropic/claude-sonnet-5-5" })).await;
        let res = h.prompt("hello", json!({})).await.unwrap();
        assert_eq!(res["text"], "All done.", "{res}");
        let body = server.requests().pop().unwrap().json();
        assert!(body["system"].to_string().contains("mare"), "system prompt missing: {}", body["system"]);
        let bash = body["tools"].as_array().unwrap().iter().find(|t| t["name"] == "bash").expect("bash tool");
        let keys: Vec<&String> = bash["input_schema"]["properties"].as_object().unwrap().keys().collect();
        assert_eq!(keys.first().map(|k| k.as_str()), Some("description"), "param order: {keys:?}");
        assert!(!bash.to_string().contains("x-mare-order"), "the order hint must not reach the provider");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn wire_schema_preserves_order_key_inside_const_and_property_names() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "model": "anthropic/claude-sonnet-5-5" })).await;
        expose(&h);
        exec(
            &h,
            r#"T:register(C, "identity_schema_probe", {
            description = "probe", parameters = mare.json.decode_lossless([=[
                {"type":"object", "properties":{"x-mare-order":{"const":{"x-mare-order":["keep"],"properties":{}}}}}
            ]=]), execute = function() return "ok" end,
        })"#,
        )
        .await;
        h.prompt("hello", json!({})).await.unwrap();
        let body = server.requests().pop().unwrap().json();
        let tool = body["tools"].as_array().unwrap().iter().find(|t| t["name"] == "identity_schema_probe").unwrap();
        assert_eq!(tool["input_schema"]["properties"]["x-mare-order"]["const"]["x-mare-order"], json!(["keep"]));
        assert_eq!(tool["input_schema"]["properties"]["x-mare-order"]["const"]["properties"], json!({}));
        h.shutdown().await;
    })
    .await
}

fn anthropic_tool_use_sse(id: &str, name: &str, input_json: &str) -> String {
    format!(
        "event: message_start\n\
         data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_{id}\",\"role\":\"assistant\",\"content\":[],\"usage\":{{\"input_tokens\":10,\"output_tokens\":1}}}}}}\n\n\
         event: content_block_start\n\
         data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"{name}\",\"input\":{{}}}}}}\n\n\
         event: content_block_delta\n\
         data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{}}}}}\n\n\
         event: content_block_stop\n\
         data: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
         event: message_delta\n\
         data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"tool_use\"}},\"usage\":{{\"output_tokens\":3}}}}\n\n\
         event: message_stop\n\
         data: {{\"type\":\"message_stop\"}}\n\n",
        serde_json::to_string(input_json).unwrap()
    )
}

#[tokio::test]
async fn anthropic_defer_loading_tools_and_tool_reference_replay() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let script = r#"
            local m = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
            local history = {
                { role = "user", content = { { type = "text", text = "find echo" } } },
                { role = "assistant", content = {
                    { type = "tool_call", id = "call_s1", name = "tool_search", arguments = { query = "echo" } },
                    { type = "tool_call", id = "call_r1", name = "read", arguments = { path = "a.txt" } },
                } },
                { role = "tool_result", tool_call_id = "call_s1", tool_name = "tool_search",
                  content = { { type = "text", text = "Loaded mcp__fake__echo" } },
                  details = { loaded_tools = { "mcp__fake__echo", "mcp__fake__missing" } } },
                { role = "tool_result", tool_call_id = "call_r1", tool_name = "read",
                  content = { { type = "text", text = "FILE-A" } } },
                { role = "assistant", content = {
                    { type = "tool_call", id = "call_s2", name = "tool_search", arguments = { query = "echo again" } },
                    { type = "tool_call", id = "call_s3", name = "tool_search", arguments = { query = "other" } },
                } },
                { role = "tool_result", tool_call_id = "call_s2", tool_name = "tool_search",
                  content = { { type = "text", text = "Already loaded mcp__fake__echo" } },
                  details = { loaded_tools = { "mcp__fake__echo" } } },
                { role = "tool_result", tool_call_id = "call_s3", tool_name = "tool_search", is_error = true,
                  content = { { type = "text", text = "search failed" } },
                  details = { loaded_tools = { "mcp__fake__other" } } },
            }
            return LLM:stream(nil, {
                model = m,
                system = "SYS",
                messages = history,
                tools = {
                    { name = "read", description = "Read", parameters = { type = "object", properties = {} } },
                    { name = "tool_search", description = "Search", parameters = { type = "object", properties = {} } },
                    { name = "mcp__fake__echo", description = "Echo", defer_loading = true, parameters = { type = "object", properties = {} } },
                    { name = "mcp__fake__other", description = "Other", defer_loading = true, parameters = { type = "object", properties = {} } },
                },
            }, function() end)
        "#;
        let f = h.lua().load(script).into_function().unwrap();
        let _: mlua::Value = f.call_async(()).await.unwrap();

        let req = server.requests().pop().expect("request recorded");
        assert!(
            req.header("anthropic-beta").is_some_and(|v| v.contains("advanced-tool-use-2025-11-20")),
            "expected advanced-tool-use beta header, got {:?}",
            req.headers
        );
        let body = req.json();
        let tools = body["tools"].as_array().unwrap();
        let by_name = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
        assert!(by_name("read").get("defer_loading").is_none());
        assert!(by_name("tool_search").get("defer_loading").is_none());
        assert_eq!(by_name("mcp__fake__echo")["defer_loading"], json!(true));
        assert_eq!(by_name("mcp__fake__other")["defer_loading"], json!(true));

        let msgs = body["messages"].as_array().unwrap();
        // First tool_result user message: two tool_result blocks first, then displaced text block.
        let tr1 = msgs[2]["content"].as_array().unwrap();
        assert_eq!(tr1.len(), 3, "expected 2 tool_results + 1 displaced text: {tr1:?}");
        assert_eq!(tr1[0]["type"], "tool_result");
        assert_eq!(tr1[0]["tool_use_id"], "call_s1");
        assert_eq!(tr1[0]["content"], json!([{ "type": "tool_reference", "tool_name": "mcp__fake__echo" }]));
        assert_eq!(tr1[1]["type"], "tool_result");
        assert_eq!(tr1[1]["tool_use_id"], "call_r1");
        assert_eq!(tr1[1]["content"], "FILE-A");
        assert_eq!(tr1[2]["type"], "text");
        assert_eq!(tr1[2]["text"], "Loaded mcp__fake__echo");

        // Second tool_result user message: duplicate load degrades to text; is_error stays text.
        let tr2 = msgs[4]["content"].as_array().unwrap();
        assert_eq!(tr2.len(), 2, "expected 2 plain tool_results: {tr2:?}");
        assert_eq!(tr2[0]["type"], "tool_result");
        assert_eq!(tr2[0]["content"], "Already loaded mcp__fake__echo");
        assert_eq!(tr2[1]["type"], "tool_result");
        assert_eq!(tr2[1]["is_error"], json!(true));
        assert_eq!(tr2[1]["content"], "search failed");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn anthropic_deferred_mcp_tool_search_preserves_tools_array_and_cache() {
    local(async {
        let mut env = TestEnv::new().await;
        let log = env.home.path().join("mcp.log");
        let mcp_cfg = json!({
            "plugins": {
                "mcp": {
                    "servers": {
                        "fake": {
                            "command": fake_mcp_bin(),
                            "args": ["tiered", log.to_string_lossy(), "0"],
                            "tools": { "shout": "hidden" }
                        }
                    }
                }
            }
        });
        // Warm the disk tool-list cache in an initial host (just like a prior session).
        let warm = env.host().config(mcp_cfg.clone()).no_session().build().await;
        expose(&warm);
        exec(
            &warm,
            r#"T:execute(nil, { id = "w1", name = "tool_search", arguments = { query = "echo" } }, {})
               C:emit("request/prepare", {})"#,
        )
        .await;
        warm.shutdown().await;

        let server = MockServer::start().await;
        server.route(
            "/anthropic",
            vec![
                Resp::sse(anthropic_tool_use_sse("t1", "tool_search", r#"{"query":"select:mcp__fake__echo"}"#)),
                Resp::sse(anthropic_tool_use_sse("t2", "mcp__fake__echo", r#"{"text":"hello"}"#)),
                Resp::sse(fixture("anthropic-text.sse")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "model": "anthropic/claude-sonnet-5-5",
                "plugins": mcp_cfg["plugins"]
            }),
        )
        .await;
        expose(&h);

        // Non-Anthropic models keep deferred MCP tools hidden until tool_search loads them.
        let openai_has_echo: bool = eval(
            &h,
            r#"local m = LLM:resolve(nil, "openai/gpt-6.1-terra")
               for _, d in ipairs(T:definitions(m)) do
                 if d.name == "mcp__fake__echo" then return true end
               end
               return false"#,
        )
        .await;
        assert!(!openai_has_echo, "non-Anthropic model must not declare deferred tools upfront");

        let res = h.prompt("use echo", json!({})).await.unwrap();
        assert_eq!(res["text"], "All done.", "{res}");

        let reqs = server.requests();
        assert_eq!(reqs.len(), 3, "expected 3 turns (tool_search -> echo -> done)");
        assert!(
            reqs[0].header("anthropic-beta").is_some_and(|v| v.contains("advanced-tool-use-2025-11-20")),
            "expected advanced-tool-use beta header on turn 1"
        );
        let b0 = reqs[0].json();
        let b1 = reqs[1].json();
        let b2 = reqs[2].json();

        let tools0 = b0["tools"].as_array().unwrap();
        let echo0 = tools0.iter().find(|t| t["name"] == "mcp__fake__echo").expect("deferred echo on turn 1");
        assert_eq!(echo0["defer_loading"], json!(true));
        let search0 = tools0.iter().find(|t| t["name"] == "tool_search").expect("tool_search on turn 1");
        assert!(search0.get("defer_loading").is_none());
        assert!(tools0.iter().all(|t| t["name"] != "mcp__fake__shout"), "hidden tool must stay excluded");

        assert_eq!(b1["tools"], b0["tools"], "tools array must stay identical after tool_search");
        assert_eq!(b2["tools"], b0["tools"], "tools array must stay identical after calling loaded tool");

        let msgs1 = b1["messages"].as_array().unwrap();
        let tool_ref_present = msgs1.iter().any(|m| {
            m["content"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|b| {
                    b["type"] == "tool_result"
                        && b["content"].as_array().is_some_and(|inner| {
                            inner.iter().any(|r| r["type"] == "tool_reference" && r["tool_name"] == "mcp__fake__echo")
                        })
                })
            })
        });
        assert!(tool_ref_present, "turn 2 must replay tool_search load as tool_reference: {msgs1:?}");

        let echo_result_present = b2["messages"].to_string().contains("echo: hello");
        assert!(echo_result_present, "turn 3 must carry mcp__fake__echo result");
        h.shutdown().await;
    })
    .await
}
