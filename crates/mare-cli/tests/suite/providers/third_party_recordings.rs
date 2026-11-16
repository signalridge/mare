//! Replay tests for recorded multi-provider cassettes from `anomalyco/opencode`
//! and `docker/docker-agent` (TEST-DATA Part A).

use super::*;

fn third_party_fixture(rel: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/third_party").join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Ref: `anomalyco/opencode` `packages/ai/test/fixtures/recordings/`:
/// - `moonshot-responses/k3-rejects-unsupported-tool-choice-none.json`
/// - `openai-compatible-chat/gemini-parallel-tool-signatures.json`
/// - `moonshot-chat/kimi-k2-6-preserves-reasoning-through-a-tool-loop-and-follow-up.json`
/// - `openai-responses/openai-responses-gpt-5-5-reasoning-continuation.json`
/// - `google-vertex/calls-a-tool.json`
#[tokio::test]
async fn opencode_recorded_provider_responses() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MOONSHOT_API_KEY", "test-moonshot");
        let server = MockServer::start().await;

        server.route(
            "/openai",
            vec![
                Resp::status(400, third_party_fixture("opencode/moonshot-responses-400-tool-choice.json")),
                Resp::sse(third_party_fixture("opencode/openai-responses-gpt-5-5-reasoning.sse")),
            ],
        );
        server.route("/compat", vec![Resp::sse(third_party_fixture("opencode/gemini-parallel-tool-signatures.sse"))]);
        server.route("/kimi", vec![Resp::sse(third_party_fixture("opencode/moonshot-kimi-k2-6-reasoning-tool.sse"))]);
        server.route("/google", vec![Resp::sse(third_party_fixture("opencode/google-vertex-tool-call.sse"))]);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "llm": { "retries": 0 },
                    "provider-openai-compat": {
                        "endpoints": {
                            "kimi": { "base_url": format!("{}/kimi", server.base) }
                        }
                    }
                }
            }),
        )
        .await;

        // 1. 400 invalid_request_error JSON body
        let bad_req = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(bad_req["stop_reason"], "error", "{bad_req}");
        assert!(bad_req["error"].as_str().is_some_and(|e| e.contains("unsupported tool_choice")), "{bad_req}");

        // 2. OpenAI Responses gpt-5.5 reasoning + encrypted content + text
        let oai_reasoning = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(oai_reasoning["stop_reason"], "stop", "{oai_reasoning}");
        assert!(
            oai_reasoning["content"].as_array().unwrap().iter().any(|b| b["type"] == "thinking"),
            "expected reasoning block: {oai_reasoning}"
        );
        assert!(!text_of(&oai_reasoning).is_empty(), "{oai_reasoning}");

        // 3. Gemini parallel tool calls over OpenAI-compat Chat SSE
        let parallel = ask(&h, "deepseek/deepseek-chat").await;
        assert_eq!(parallel["stop_reason"], "tool_use", "{parallel}");
        let calls: Vec<&Value> =
            parallel["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_call").collect();
        assert_eq!(calls.len(), 2, "expected 2 parallel get_weather calls: {calls:?}");
        assert_eq!(calls[0]["name"], "get_weather");
        assert_eq!(calls[0]["arguments"]["city"], "Paris");
        assert_eq!(calls[1]["name"], "get_weather");
        assert_eq!(calls[1]["arguments"]["city"], "Tokyo");
        assert_eq!(parallel["usage"]["input"], 74, "{parallel}");
        assert_eq!(parallel["usage"]["output"], 32, "{parallel}");

        // 4. Moonshot kimi-k2.6 Chat SSE with reasoning_content + tool_calls
        let kimi = ask(&h, "kimi/kimi-k2-thinking").await;
        assert_eq!(kimi["stop_reason"], "tool_use", "{kimi}");
        let kimi_content = kimi["content"].as_array().unwrap();
        assert!(kimi_content.iter().any(|b| b["type"] == "thinking"), "{kimi}");
        assert!(kimi_content.iter().any(|b| b["type"] == "tool_call"), "{kimi}");
        assert_eq!(kimi["usage"]["input"], 84, "{kimi}");
        assert_eq!(kimi["usage"]["output"], 96, "{kimi}");

        // 5. Google Vertex Gemini SSE with thoughtSignature + functionCall
        let g = ask(&h, "google/gemini-2.5-pro").await;
        assert_eq!(g["stop_reason"], "tool_use", "{g}");
        let g_content = g["content"].as_array().unwrap();
        let g_call = g_content.iter().find(|b| b["type"] == "tool_call").expect("tool_call");
        assert_eq!(g_call["name"], "lookup_weather");
        assert_eq!(g_call["arguments"]["city"], "Paris");
        assert!(g_call["signature"].as_str().is_some_and(|s| !s.is_empty()), "{g_call}");
        assert_eq!(g["usage"]["input"], 39, "{g}");
        assert_eq!(g["usage"]["reasoning"], 101, "{g}");

        h.shutdown().await;
    })
    .await
}

/// Ref: `docker/docker-agent` `e2e/testdata/cassettes/`:
/// - `TestExec_Anthropic_ToolCall.yaml`
/// - `TestExec_OpenAI_WithThinkingBudget.yaml`
/// - `TestExec_Gemini_SamplingWithTools.yaml`
#[tokio::test]
async fn docker_agent_recorded_cassettes() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        server.route("/anthropic", vec![Resp::sse(third_party_fixture("docker-agent/anthropic-tool-call-turn0.sse"))]);
        server.route(
            "/openai",
            vec![Resp::sse(third_party_fixture("docker-agent/openai-responses-thinking-budget.sse"))],
        );
        server.route("/google", vec![Resp::sse(third_party_fixture("docker-agent/gemini-sampling-tools-turn0.sse"))]);

        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let ant = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(ant["stop_reason"], "tool_use", "{ant}");
        let ant_call = ant["content"].as_array().unwrap().iter().find(|b| b["type"] == "tool_call").unwrap();
        assert_eq!(ant_call["name"], "list_directory");
        assert_eq!(ant_call["arguments"]["path"], "testdata/working_dir");
        assert_eq!(ant["usage"]["input"], 3, "{ant}");
        assert_eq!(ant["usage"]["cache_write"], 1276, "{ant}");
        assert_eq!(ant["usage"]["output"], 58, "{ant}");

        let oai = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(oai["stop_reason"], "stop", "{oai}");
        let oai_content = oai["content"].as_array().unwrap();
        let thinking = oai_content.iter().find(|b| b["type"] == "thinking").expect("thinking block");
        assert!(thinking["text"].as_str().unwrap().contains("Providing a simple arithmetic answer"), "{thinking}");
        assert!(!text_of(&oai).is_empty(), "{oai}");

        let gem = ask(&h, "google/gemini-2.5-pro").await;
        assert_eq!(gem["stop_reason"], "tool_use", "{gem}");
        let gem_call = gem["content"].as_array().unwrap().iter().find(|b| b["type"] == "tool_call").unwrap();
        assert_eq!(gem_call["name"], "ask_with_calculator");
        assert_eq!(gem_call["arguments"]["question"], "What is 17 plus 25?");
        assert_eq!(gem["usage"]["input"], 128, "{gem}");
        assert_eq!(gem["usage"]["output"], 87, "{gem}");
        assert_eq!(gem["usage"]["reasoning"], 61, "{gem}");

        h.shutdown().await;
    })
    .await
}
