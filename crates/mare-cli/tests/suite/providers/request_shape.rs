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
