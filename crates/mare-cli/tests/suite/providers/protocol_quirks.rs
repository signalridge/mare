//! Protocol quirks across the four built-in wires (M10-S0, after magpie gateway quirk list):
//! 1. Thinking signatures: replay signed/redacted blocks to the same provider/model, never
//!    fabricate empty signatures, and strip foreign signatures when switching providers.
//! 2. Tool call IDs: deduplicate repeated IDs across turns, deterministically synthesize missing
//!    IDs (stable across replays), and sanitize/truncate to each wire's format and length limit.
//! 3. Encrypted reasoning content (Responses `encrypted_content`): replay only to the same
//!    provider and model; drop when switching model/provider; keep summary-only when absent.
//! 4. `Retry-After` capping (`llm.retry_after_max_ms`): fail immediately without sleeping when the
//!    server asks for longer than the configured cap.

use std::time::{Duration, Instant};

use super::*;

/// Runs `LLM:stream` with a JSON-encoded `messages` array and optional `tools` array.
async fn stream_with_history(h: &Host, model: &str, messages: Value, tools: Option<Value>) -> Value {
    let code = r#"
local ref, msgs_json, tools_json = ...
local m = assert(LLM:resolve(nil, ref), "unknown model " .. ref)
local msgs = mare.json.decode(msgs_json)
local tools = tools_json and mare.json.decode(tools_json) or nil
return LLM:stream(nil, {
  model = m,
  system = "SYSTEM-PROMPT",
  messages = msgs,
  tools = tools,
  effort = "high",
  no_fallback = true,
}, function() end)
"#;
    let f = h.lua().load(code).into_function().unwrap();
    let tools_str = tools.map(|t| t.to_string());
    let v: mlua::Value =
        f.call_async((model, messages.to_string(), tools_str)).await.unwrap_or_else(|e| panic!("{model}: {e}"));
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

fn read_tool_decl() -> Value {
    json!([{
        "name": "read",
        "description": "Read a file",
        "parameters": {
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }
    }])
}

// ---- 1. Thinking signatures --------------------------------------------------------------------

#[tokio::test]
async fn thinking_signature_replays_signed_and_redacted_and_drops_empty_or_missing_on_anthropic() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        let history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "step 1" }] },
            {
                "role": "assistant",
                "provider": "anthropic",
                "model": "claude-sonnet-5-5",
                "content": [
                    { "type": "thinking", "text": "signed thought", "signature": "sig_valid_123" },
                    { "type": "thinking", "text": "", "signature": "redacted_blob", "redacted": true },
                    { "type": "thinking", "text": "empty sig thought", "signature": "" },
                    { "type": "thinking", "text": "missing sig thought" },
                    { "type": "text", "text": "done 1" }
                ]
            },
            { "role": "user", "content": [{ "type": "text", "text": "step 2" }] }
        ]);

        let msg = stream_with_history(&h, "anthropic/claude-sonnet-5-5", history, None).await;
        assert_eq!(msg["stop_reason"], "stop", "{msg}");

        let body = server.requests().pop().unwrap().json();
        let asst = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("assistant message");
        let blocks = asst["content"].as_array().unwrap();

        assert_eq!(
            blocks,
            &vec![
                json!({ "type": "thinking", "thinking": "signed thought", "signature": "sig_valid_123" }),
                json!({ "type": "redacted_thinking", "data": "redacted_blob" }),
                json!({ "type": "text", "text": "done 1" }),
            ],
            "only valid signed & redacted thinking blocks may replay; empty/missing signatures must be dropped, never fabricated"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn thinking_signature_cross_provider_strips_foreign_signatures() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/openai", vec![Resp::sse(responses_text("ok"))]);
        server.route("/compat", vec![Resp::sse(compat_events(&[compat_text("ok"), compat_stop()]))]);
        server.route("/google", vec![Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse"))]);
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        let anthropic_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "hi" }] },
            {
                "role": "assistant",
                "provider": "anthropic",
                "model": "claude-sonnet-5-5",
                "content": [
                    { "type": "thinking", "text": "anthropic secret thought", "signature": "sig_anthropic_only" },
                    { "type": "thinking", "text": "", "signature": "redacted_anthropic", "redacted": true },
                    { "type": "text", "text": "hello" }
                ]
            },
            { "role": "user", "content": [{ "type": "text", "text": "next" }] }
        ]);

        // Anthropic -> Responses, Chat Completions, Google: foreign signatures must be stripped
        for target in ["openai/gpt-6.1-terra", "deepseek/deepseek-reasoner", "google/gemini-2.5-pro"] {
            let msg = stream_with_history(&h, target, anthropic_history.clone(), None).await;
            assert!(msg.get("error").is_none_or(Value::is_null), "{target}: {msg}");
            let raw = server.requests().pop().unwrap().body;
            assert!(!raw.contains("sig_anthropic_only"), "{target} leaked anthropic signature: {raw}");
            assert!(!raw.contains("redacted_anthropic"), "{target} leaked anthropic redacted block: {raw}");
        }

        // Google -> Google (same provider): thoughtSignature preserved on thinking & tool_call
        let google_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "read" }] },
            {
                "role": "assistant",
                "provider": "google",
                "model": "gemini-2.5-pro",
                "content": [
                    { "type": "thinking", "text": "google thought", "signature": "dHNpZ19nb29nbGVfdGhpbms=" },
                    { "type": "tool_call", "id": "gcall_1", "name": "read", "arguments": { "path": "a.txt" }, "signature": "dHNpZ19nb29nbGVfY2FsbA==" }
                ]
            },
            { "role": "tool_result", "tool_call_id": "gcall_1", "tool_name": "read", "content": [{ "type": "text", "text": "ok" }] }
        ]);
        stream_with_history(&h, "google/gemini-2.5-pro", google_history.clone(), Some(read_tool_decl())).await;
        let g_req = server.requests().pop().unwrap().body;
        assert!(g_req.contains("dHNpZ19nb29nbGVfdGhpbms="), "google should replay its own thinking thoughtSignature: {g_req}");
        assert!(g_req.contains("dHNpZ19nb29nbGVfY2FsbA=="), "google should replay its own tool_call thoughtSignature: {g_req}");

        // Google -> Anthropic (cross provider): Google thoughtSignature stripped
        stream_with_history(&h, "anthropic/claude-sonnet-5-5", google_history, Some(read_tool_decl())).await;
        let a_req = server.requests().pop().unwrap().body;
        assert!(!a_req.contains("dHNpZ19nb29nbGVfdGhpbms="), "anthropic must strip google thoughtSignature: {a_req}");
        assert!(!a_req.contains("dHNpZ19nb29nbGVfY2FsbA=="), "anthropic must strip google tool_call signature: {a_req}");

        h.shutdown().await;
    })
    .await
}

// ---- 2. Tool call IDs --------------------------------------------------------------------------

#[tokio::test]
async fn tool_call_id_formats_and_truncates_per_wire() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        server.route("/openai", vec![Resp::sse(responses_text("ok"))]);
        server.route("/compat", vec![Resp::sse(compat_events(&[compat_text("ok"), compat_stop()]))]);
        server.route("/google", vec![Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        let long_dirty_id = format!("bad:id/with.chars!_{}", "x".repeat(80));
        let history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "read" }] },
            {
                "role": "assistant",
                "provider": "other",
                "content": [
                    { "type": "tool_call", "id": long_dirty_id, "name": "read", "arguments": { "path": "a.txt" } }
                ]
            },
            {
                "role": "tool_result",
                "tool_call_id": long_dirty_id,
                "tool_name": "read",
                "content": [{ "type": "text", "text": "ok" }]
            }
        ]);

        let valid_chars =
            |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');

        // Anthropic: [A-Za-z0-9_-], max 64
        stream_with_history(&h, "anthropic/claude-sonnet-5-5", history.clone(), Some(read_tool_decl())).await;
        let a_body = server.requests().pop().unwrap().json();
        let a_call_id = a_body["messages"][1]["content"][0]["id"].as_str().unwrap().to_string();
        let a_res_id = a_body["messages"][2]["content"][0]["tool_use_id"].as_str().unwrap().to_string();
        assert_eq!(a_call_id, a_res_id);
        assert!(valid_chars(&a_call_id) && a_call_id.len() <= 64, "anthropic id: {a_call_id}");

        // Responses: [A-Za-z0-9_-], max 64
        stream_with_history(&h, "openai/gpt-6.1-terra", history.clone(), Some(read_tool_decl())).await;
        let o_body = server.requests().pop().unwrap().json();
        let o_input = o_body["input"].as_array().unwrap();
        let o_call_id =
            o_input.iter().find(|i| i["type"] == "function_call").unwrap()["call_id"].as_str().unwrap().to_string();
        let o_res_id = o_input.iter().find(|i| i["type"] == "function_call_output").unwrap()["call_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(o_call_id, o_res_id);
        assert!(valid_chars(&o_call_id) && o_call_id.len() <= 64, "responses id: {o_call_id}");

        // Chat Completions: [A-Za-z0-9_-], max 40
        stream_with_history(&h, "deepseek/deepseek-reasoner", history.clone(), Some(read_tool_decl())).await;
        let c_body = server.requests().pop().unwrap().json();
        let c_msgs = c_body["messages"].as_array().unwrap();
        let c_call_id = c_msgs.iter().find(|m| m["role"] == "assistant").unwrap()["tool_calls"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let c_res_id =
            c_msgs.iter().find(|m| m["role"] == "tool").unwrap()["tool_call_id"].as_str().unwrap().to_string();
        assert_eq!(c_call_id, c_res_id);
        assert!(valid_chars(&c_call_id) && c_call_id.len() <= 40, "chat id: {c_call_id}");

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
#[ignore = "M10-S0 baseline failure: history.lua id_map does not deduplicate identical raw tool_call IDs across turns (left=\"fc_0\" == right=\"fc_0\")"]
async fn tool_call_id_duplicate_ids_across_turns_are_deduplicated_on_all_wires() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        server.route("/openai", vec![Resp::sse(responses_text("ok"))]);
        server.route("/compat", vec![Resp::sse(compat_events(&[compat_text("ok"), compat_stop()]))]);
        server.route("/google", vec![Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        let history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "read 1" }] },
            { "role": "assistant", "content": [{ "type": "tool_call", "id": "fc_0", "name": "read", "arguments": { "path": "a.txt" } }] },
            { "role": "tool_result", "tool_call_id": "fc_0", "tool_name": "read", "content": [{ "type": "text", "text": "A" }] },
            { "role": "user", "content": [{ "type": "text", "text": "read 2" }] },
            { "role": "assistant", "content": [{ "type": "tool_call", "id": "fc_0", "name": "read", "arguments": { "path": "b.txt" } }] },
            { "role": "tool_result", "tool_call_id": "fc_0", "tool_name": "read", "content": [{ "type": "text", "text": "B" }] }
        ]);

        // Anthropic
        stream_with_history(&h, "anthropic/claude-sonnet-5-5", history.clone(), Some(read_tool_decl())).await;
        let a_msgs = server.requests().pop().unwrap().json()["messages"].as_array().unwrap().clone();
        let a_calls: Vec<String> = a_msgs
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .filter(|b| b["type"] == "tool_use")
            .map(|b| b["id"].as_str().unwrap().to_string())
            .collect();
        let a_outs: Vec<String> = a_msgs
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .filter(|b| b["type"] == "tool_result")
            .map(|b| b["tool_use_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(a_calls.len(), 2);
        assert_ne!(a_calls[0], a_calls[1], "anthropic duplicate tool_call ids must be deduplicated");
        assert_eq!(a_calls, a_outs);

        // Responses
        stream_with_history(&h, "openai/gpt-6.1-terra", history.clone(), Some(read_tool_decl())).await;
        let o_input = server.requests().pop().unwrap().json()["input"].as_array().unwrap().clone();
        let o_calls: Vec<String> = o_input.iter().filter(|i| i["type"] == "function_call").map(|i| i["call_id"].as_str().unwrap().to_string()).collect();
        let o_outs: Vec<String> = o_input.iter().filter(|i| i["type"] == "function_call_output").map(|i| i["call_id"].as_str().unwrap().to_string()).collect();
        assert_eq!(o_calls.len(), 2);
        assert_ne!(o_calls[0], o_calls[1], "responses duplicate call_ids must be deduplicated");
        assert_eq!(o_calls, o_outs);

        // Chat Completions
        stream_with_history(&h, "deepseek/deepseek-reasoner", history.clone(), Some(read_tool_decl())).await;
        let c_msgs = server.requests().pop().unwrap().json()["messages"].as_array().unwrap().clone();
        let c_calls: Vec<String> = c_msgs.iter().filter(|m| m["role"] == "assistant").map(|m| m["tool_calls"][0]["id"].as_str().unwrap().to_string()).collect();
        let c_outs: Vec<String> = c_msgs.iter().filter(|m| m["role"] == "tool").map(|m| m["tool_call_id"].as_str().unwrap().to_string()).collect();
        assert_eq!(c_calls.len(), 2);
        assert_ne!(c_calls[0], c_calls[1], "chat duplicate tool_call ids must be deduplicated");
        assert_eq!(c_calls, c_outs);

        // Google
        stream_with_history(&h, "google/gemini-2.5-pro", history, Some(read_tool_decl())).await;
        let g_contents = server.requests().pop().unwrap().json()["contents"].as_array().unwrap().clone();
        let g_calls: Vec<String> = g_contents.iter().filter(|c| c["role"] == "model").map(|c| c["parts"][0]["functionCall"]["id"].as_str().unwrap_or("").to_string()).collect();
        let g_outs: Vec<String> = g_contents.iter().filter_map(|c| c["parts"][0].get("functionResponse")).map(|r| r["id"].as_str().unwrap_or("").to_string()).collect();
        assert_eq!(g_calls.len(), 2);
        assert_ne!(g_calls[0], g_calls[1], "google duplicate functionCall ids must be deduplicated");
        assert_eq!(g_calls, g_outs);

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
#[ignore = "M10-S0 baseline failure: provider-openai-compat.lua uses random_hex(8) and provider-google.lua uses task.now(), so missing IDs differ across replays"]
async fn tool_call_id_missing_id_is_deterministic_across_replays() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        let compat_rec_42 = compat_events(&[
            json!({"id":"chatcmpl_rec_42","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":"{\"path\":\"a.txt\"}"}},{"index":1,"function":{"name":"read","arguments":"{\"path\":\"b.txt\"}"}}]}}]}),
            json!({"id":"chatcmpl_rec_42","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]);
        let compat_rec_43 = compat_events(&[
            json!({"id":"chatcmpl_rec_43","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":"{\"path\":\"c.txt\"}"}}]}}]}),
            json!({"id":"chatcmpl_rec_43","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]);
        server.route("/compat", vec![Resp::sse(compat_rec_42.clone()), Resp::sse(compat_rec_43), Resp::sse(compat_rec_42)]);

        let google_rec_42 = format!(
            "data: {}\n\n",
            json!({
                "responseId": "resp_google_42",
                "candidates": [{
                    "content": { "role": "model", "parts": [
                        { "functionCall": { "name": "read", "args": { "path": "a.txt" } } },
                        { "functionCall": { "name": "read", "args": { "path": "b.txt" } } }
                    ] },
                    "finishReason": "STOP"
                }]
            })
        );
        let google_rec_43 = format!(
            "data: {}\n\n",
            json!({
                "responseId": "resp_google_43",
                "candidates": [{
                    "content": { "role": "model", "parts": [{ "functionCall": { "name": "read", "args": { "path": "c.txt" } } }] },
                    "finishReason": "STOP"
                }]
            })
        );
        server.route("/google", vec![Resp::sse(google_rec_42.clone()), Resp::sse(google_rec_43), Resp::sse(google_rec_42)]);

        let h = provider_host(&mut env, &server, json!({})).await;

        let tool_ids = |msg: &Value| -> Vec<String> {
            msg["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|b| b["type"] == "tool_call")
                .map(|b| b["id"].as_str().unwrap().to_string())
                .collect()
        };

        let c_a1 = tool_ids(&ask(&h, "deepseek/deepseek-reasoner").await);
        let c_b = tool_ids(&ask(&h, "deepseek/deepseek-reasoner").await);
        let c_a2 = tool_ids(&ask(&h, "deepseek/deepseek-reasoner").await);
        assert_eq!(c_a1.len(), 2);
        assert!(c_a1.iter().all(|id| !id.is_empty()));
        assert_ne!(c_a1[0], c_a1[1], "chat: multiple missing IDs in one record must be distinct: {c_a1:?}");
        assert_eq!(c_b.len(), 1);
        assert!(!c_b[0].is_empty());
        assert_ne!(c_b[0], c_a1[0], "chat: different records must produce distinct IDs");
        assert_ne!(c_b[0], c_a1[1], "chat: different records must produce distinct IDs");
        assert_eq!(c_a1, c_a2, "chat: repeated replay of same record must produce identical IDs");

        let g_a1 = tool_ids(&ask(&h, "google/gemini-2.5-pro").await);
        let g_b = tool_ids(&ask(&h, "google/gemini-2.5-pro").await);
        let g_a2 = tool_ids(&ask(&h, "google/gemini-2.5-pro").await);
        assert_eq!(g_a1.len(), 2);
        assert!(g_a1.iter().all(|id| !id.is_empty()));
        assert_ne!(g_a1[0], g_a1[1], "google: multiple missing IDs in one record must be distinct: {g_a1:?}");
        assert_eq!(g_b.len(), 1);
        assert!(!g_b[0].is_empty());
        assert_ne!(g_b[0], g_a1[0], "google: different records must produce distinct IDs");
        assert_ne!(g_b[0], g_a1[1], "google: different records must produce distinct IDs");
        assert_eq!(g_a1, g_a2, "google: repeated replay of same record must produce identical IDs");

        h.shutdown().await;
    })
    .await
}

// ---- 3. Encrypted reasoning content (Responses encrypted_content) ------------------------------

#[tokio::test]
async fn encrypted_content_replayed_only_to_same_provider_and_model() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENCODE_API_KEY", "test-opencode");
        let server = MockServer::start().await;
        server.route(
            "/openai",
            vec![
                Resp::sse(fixture("openai-responses.sse")),
                Resp::sse(responses_text("same-model-ok")),
                Resp::sse(responses_text("other-model-ok")),
            ],
        );
        server.route("/og", vec![Resp::sse(responses_text("other-provider-ok"))]);
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "models": { "opencode-go/gpt-6.1-terra": { "route": "responses" } },
                "plugins": { "provider-opencode-go": { "base_url": server.base, "routes": { "responses": { "path": "/og" } } } }
            }),
        )
        .await;

        let first = ask(&h, "openai/gpt-6.1-terra").await;
        let mut history = vec![
            json!({ "role": "user", "content": [{ "type": "text", "text": "read main" }] }),
            first.clone(),
        ];
        for b in first["content"].as_array().unwrap() {
            if b["type"] == "tool_call" {
                history.push(json!({
                    "role": "tool_result",
                    "tool_call_id": b["id"],
                    "tool_name": b["name"],
                    "content": [{ "type": "text", "text": "fn main() {}" }]
                }));
            }
        }
        let history = Value::Array(history);

        // Same provider + same model -> encrypted_content MUST be replayed
        stream_with_history(&h, "openai/gpt-6.1-terra", history.clone(), Some(read_tool_decl())).await;
        let same_req = server.requests().pop().unwrap().json();
        let r_item = same_req["input"].as_array().unwrap().iter().find(|i| i["type"] == "reasoning").expect("reasoning item");
        assert_eq!(r_item["encrypted_content"], "enc123", "same provider+model must carry encrypted_content");

        // Same provider + DIFFERENT model -> encrypted_content MUST be dropped
        stream_with_history(&h, "openai/gpt-5.4", history.clone(), Some(read_tool_decl())).await;
        let diff_model_req = server.requests().pop().unwrap().body;
        assert!(!diff_model_req.contains("enc123"), "switching model on same provider must drop encrypted_content: {diff_model_req}");

        // DIFFERENT provider + SAME model (same Responses wire) -> encrypted_content MUST be dropped
        stream_with_history(&h, "opencode-go/gpt-6.1-terra", history.clone(), Some(read_tool_decl())).await;
        let diff_prov_req = server.requests().pop().unwrap().body;
        assert!(
            !diff_prov_req.contains("enc123"),
            "switching provider with same model id must drop encrypted_content: {diff_prov_req}"
        );

        // DIFFERENT provider (Anthropic wire) -> encrypted_content MUST be dropped
        stream_with_history(&h, "anthropic/claude-sonnet-5-5", history, Some(read_tool_decl())).await;
        let anth_req = server.requests().pop().unwrap().body;
        assert!(!anth_req.contains("enc123"), "switching to anthropic must drop encrypted_content: {anth_req}");

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn encrypted_content_absent_from_gateway_keeps_summary_only() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENCODE_API_KEY", "test-opencode");
        let server = MockServer::start().await;
        let no_enc_sse = responses_event(json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": { "id": "rs_noenc", "type": "reasoning", "summary": [{ "type": "summary_text", "text": "Gateway summary only." }] }
        })) + &responses_event(json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": { "id": "fc_1", "type": "function_call", "call_id": "call_gw", "name": "read", "arguments": "{\"path\":\"a.txt\"}" }
        })) + &responses_event(json!({ "type": "response.completed", "response": { "usage": {} } }));
        server.route("/og", vec![Resp::sse(no_enc_sse), Resp::sse(responses_text("done"))]);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "models": { "opencode-go/gpt-6.1-terra": { "route": "responses" } },
                "plugins": { "provider-opencode-go": { "base_url": server.base, "routes": { "responses": { "path": "/og" } } } }
            }),
        )
        .await;

        let first = ask(&h, "opencode-go/deepseek-v4.1-flash").await;
        let history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "read" }] },
            first,
            { "role": "tool_result", "tool_call_id": "call_gw", "tool_name": "read", "content": [{ "type": "text", "text": "ok" }] }
        ]);
        stream_with_history(&h, "opencode-go/deepseek-v4.1-flash", history, Some(read_tool_decl())).await;
        let req = server.requests().pop().unwrap().json();
        let r_item = req["input"].as_array().unwrap().iter().find(|i| i["type"] == "reasoning").expect("reasoning item");
        assert_eq!(r_item["summary"][0]["text"], "Gateway summary only.");
        assert!(r_item.get("encrypted_content").is_none(), "must not invent encrypted_content: {r_item}");

        h.shutdown().await;
    })
    .await
}

// ---- 4. Retry-After capping (llm.retry_after_max_ms) -------------------------------------------

#[tokio::test]
async fn retry_after_above_configured_max_ms_fails_immediately_without_sleeping() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/anthropic",
            vec![Resp::status(429, "{}").header("retry-after", "30"), Resp::sse(fixture("anthropic-text.sse"))],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retry_after_max_ms": 5000 } } })).await;
        let t0 = Instant::now();
        let msg = ask(&h, "anthropic/claude-sonnet-5-5").await;
        let elapsed = t0.elapsed();

        assert_eq!(msg["stop_reason"], "error", "{msg}");
        assert_eq!(msg["error_kind"], "retry_delay_too_long", "{msg}");
        let err = msg["error"].as_str().unwrap();
        assert!(err.contains("asked to wait 30s") && err.contains("limit 5s"), "{err}");
        assert_eq!(server.count("/anthropic"), 1, "must not retry when Retry-After exceeds cap");
        assert!(elapsed < Duration::from_secs(2), "must not sleep for Retry-After over cap: {elapsed:?}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn retry_after_from_error_body_above_max_ms_fails_without_sleeping() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let body = r#"{"error":{"message":"Rate limit reached. Please try again in 60s."}}"#;
        server.route(
            "/compat",
            vec![Resp::status(429, body), Resp::sse(compat_events(&[compat_text("ok"), compat_stop()]))],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retry_after_max_ms": 2000 } } })).await;
        let t0 = Instant::now();
        let msg = ask(&h, "deepseek/deepseek-reasoner").await;
        let elapsed = t0.elapsed();

        assert_eq!(msg["stop_reason"], "error", "{msg}");
        assert_eq!(msg["error_kind"], "retry_delay_too_long", "{msg}");
        let err = msg["error"].as_str().unwrap();
        assert!(err.contains("asked to wait 60s") && err.contains("limit 2s"), "{err}");
        assert_eq!(server.count("/compat"), 1);
        assert!(elapsed < Duration::from_secs(2), "must not sleep: {elapsed:?}");
        h.shutdown().await;
    })
    .await
}

// ---- 5. PROV-W1 wire protocol fixes ------------------------------------------------------------

/// Ref: magpie `internal/gateway/chattidy.go:828-834,846-875` (`noReasoning = " "`),
/// `chat.go:415-417` (`chatReplaysReasoning`: host or model contains "deepseek").
#[tokio::test]
async fn deepseek_chat_tool_turn_without_reasoning_emits_space_placeholder() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENROUTER_API_KEY", "test-or");
        let server = MockServer::start().await;
        let ok = || Resp::sse(compat_events(&[compat_text("ok"), compat_stop()]));
        server.route("/compat", vec![ok(), ok()]);
        server.route("/openrouter", vec![ok()]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-openai-compat": { "endpoints": {
                "openrouter": { "base_url": format!("{}/openrouter", server.base) }
            } } } }),
        )
        .await;

        let cross_provider_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "read" }] },
            {
                "role": "assistant",
                "provider": "anthropic",
                "model": "claude-sonnet-5-5",
                "content": [
                    { "type": "thinking", "text": "anthropic thought", "signature": "sig_a" },
                    { "type": "tool_call", "id": "call_1", "name": "read", "arguments": { "path": "a.txt" } }
                ]
            },
            { "role": "tool_result", "tool_call_id": "call_1", "tool_name": "read", "content": [{ "type": "text", "text": "ok" }] }
        ]);

        // 1. Cross-provider switch into deepseek/deepseek-reasoner
        stream_with_history(&h, "deepseek/deepseek-reasoner", cross_provider_history.clone(), Some(read_tool_decl())).await;
        let b1 = server.requests().pop().unwrap().json();
        let a1 = b1["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap();
        assert_eq!(a1["reasoning_content"], " ", "cross-provider tool turn on deepseek must emit space placeholder: {a1}");

        // 2. Same-provider deepseek-reasoner with empty/missing thinking
        let empty_same_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "read" }] },
            {
                "role": "assistant",
                "provider": "deepseek",
                "model": "deepseek-reasoner",
                "content": [
                    { "type": "thinking", "text": "" },
                    { "type": "tool_call", "id": "call_2", "name": "read", "arguments": { "path": "b.txt" } }
                ]
            },
            { "role": "tool_result", "tool_call_id": "call_2", "tool_name": "read", "content": [{ "type": "text", "text": "ok" }] }
        ]);
        stream_with_history(&h, "deepseek/deepseek-reasoner", empty_same_history, Some(read_tool_decl())).await;
        let b2 = server.requests().pop().unwrap().json();
        let a2 = b2["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap();
        assert_eq!(a2["reasoning_content"], " ", "empty thinking on deepseek tool turn must emit space placeholder: {a2}");

        // 3. Non-deepseek endpoint serving a deepseek model (openrouter/deepseek/deepseek-chat)
        stream_with_history(&h, "openrouter/deepseek/deepseek-chat", cross_provider_history, Some(read_tool_decl())).await;
        let b3 = server.requests().pop().unwrap().json();
        let a3 = b3["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap();
        assert_eq!(a3["reasoning_content"], " ", "deepseek model on openrouter must emit space placeholder: {a3}");

        // 4. Plain assistant answer (no tool_calls) -> switch to DeepSeek -> request with tools:
        //    DeepSeek thinking mode with tools requires reasoning_content on prior plain assistant turns too.
        server.route("/compat", vec![ok()]);
        let plain_then_tools_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "hello" }] },
            {
                "role": "assistant",
                "provider": "anthropic",
                "model": "claude-sonnet-5-5",
                "content": [{ "type": "text", "text": "hi there" }]
            },
            { "role": "user", "content": [{ "type": "text", "text": "now read a.txt" }] }
        ]);
        stream_with_history(&h, "deepseek/deepseek-reasoner", plain_then_tools_history, Some(read_tool_decl())).await;
        let b4 = server.requests().pop().unwrap().json();
        let a4 = b4["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap();
        assert_eq!(a4["reasoning_content"], " ", "prior plain assistant turn with tools on deepseek must emit space placeholder: {a4}");

        h.shutdown().await;
    })
    .await
}

/// Ref: magpie `internal/gateway/responses.go:1166-1290` (`replaysReasoning`, `withReasoningText`, `noReasoningItem`).
#[tokio::test]
async fn deepseek_responses_tool_turn_without_reasoning_prepends_space_reasoning_item() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENCODE_API_KEY", "test-opencode");
        let server = MockServer::start().await;
        server.route("/og", vec![Resp::sse(responses_text("ok"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-opencode-go": { "base_url": server.base, "routes": { "responses": { "path": "/og" } } } } }),
        )
        .await;

        let history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "read" }] },
            {
                "role": "assistant",
                "provider": "anthropic",
                "model": "claude-sonnet-5-5",
                "content": [
                    { "type": "tool_call", "id": "call_1", "name": "read", "arguments": { "path": "a.txt" } }
                ]
            },
            { "role": "tool_result", "tool_call_id": "call_1", "tool_name": "read", "content": [{ "type": "text", "text": "ok" }] }
        ]);

        stream_with_history(&h, "opencode-go/deepseek-v4.1-flash", history, Some(read_tool_decl())).await;
        let req = server.requests().pop().unwrap().json();
        let input = req["input"].as_array().unwrap();
        let r_idx = input
            .iter()
            .position(|i| i["type"] == "reasoning")
            .unwrap_or_else(|| panic!("expected placeholder reasoning item before function_call: {input:?}"));
        let fc_idx = input.iter().position(|i| i["type"] == "function_call").unwrap();
        assert!(r_idx < fc_idx, "reasoning item must precede function_call: {input:?}");
        assert_eq!(input[r_idx]["content"][0]["type"], "reasoning_text");
        assert_eq!(input[r_idx]["content"][0]["text"], " ");

        // Plain assistant answer -> switch to DeepSeek Responses -> request with tools
        server.route("/og", vec![Resp::sse(responses_text("ok"))]);
        let plain_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "hi" }] },
            {
                "role": "assistant",
                "provider": "anthropic",
                "model": "claude-sonnet-5-5",
                "content": [{ "type": "text", "text": "hello" }]
            },
            { "role": "user", "content": [{ "type": "text", "text": "read a.txt" }] }
        ]);
        stream_with_history(&h, "opencode-go/deepseek-v4.1-flash", plain_history, Some(read_tool_decl())).await;
        let req2 = server.requests().pop().unwrap().json();
        let input2 = req2["input"].as_array().unwrap();
        let r2_idx = input2
            .iter()
            .position(|i| i["type"] == "reasoning")
            .unwrap_or_else(|| panic!("expected placeholder reasoning item for prior plain assistant turn: {input2:?}"));
        assert_eq!(input2[r2_idx]["content"][0]["text"], " ");

        h.shutdown().await;
    })
    .await
}

/// Ref: magpie `internal/gateway/gemini_signature.go:36-40,189,434`, `codeassist.go:33`;
/// pi `packages/ai/src/api/google-shared.ts:157-162,225-256` & `test/google-shared-signed-empty-blocks.test.ts:58-126`.
#[tokio::test]
async fn google_gemini3_signatures_ids_and_signed_empty_blocks() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/google",
            vec![
                Resp::sse(fixture("google.sse")),
                Resp::sse(fixture("google.sse")),
                Resp::sse(fixture("google.sse")),
                Resp::sse(fixture("google.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        let valid_sig = "AAAAAAAAAAAAAAAAAAAAAA==";

        // 1. Gemini 3: signed empty thinking + signed empty text preserved; unsigned empty blocks dropped;
        //    parallel functionCall in same turn keeps valid base64 sig on 1st call and leaves 2nd call unsigned (no validator skip);
        //    functionCall.id & functionResponse.id included.
        let g3_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "go" }] },
            {
                "role": "assistant",
                "provider": "google",
                "model": "gemini-3-pro-preview",
                "content": [
                    { "type": "thinking", "text": "", "signature": valid_sig },
                    { "type": "thinking", "text": "" },
                    { "type": "text", "text": "", "signature": valid_sig },
                    { "type": "text", "text": "   " },
                    { "type": "tool_call", "id": "gcall_1", "name": "read", "arguments": { "path": "a.txt" }, "signature": valid_sig },
                    { "type": "tool_call", "id": "gcall_2", "name": "read", "arguments": { "path": "b.txt" } }
                ]
            },
            { "role": "tool_result", "tool_call_id": "gcall_1", "tool_name": "read", "content": [{ "type": "text", "text": "A" }] },
            { "role": "tool_result", "tool_call_id": "gcall_2", "tool_name": "read", "content": [{ "type": "text", "text": "B" }] }
        ]);
        stream_with_history(&h, "google/gemini-3-pro-preview", g3_history, Some(read_tool_decl())).await;
        let b1 = server.requests().pop().unwrap().json();
        let contents1 = b1["contents"].as_array().unwrap();
        let model_parts = contents1[1]["parts"].as_array().unwrap();
        // Expect: signed empty thinking, signed empty text, functionCall 1, functionCall 2 (4 parts)
        assert_eq!(model_parts.len(), 4, "unsigned empty blocks must be dropped, signed empty kept: {model_parts:?}");
        assert_eq!(model_parts[0]["thought"], json!(true));
        assert_eq!(model_parts[0]["thoughtSignature"], valid_sig);
        assert_eq!(model_parts[1]["text"], "");
        assert_eq!(model_parts[1]["thoughtSignature"], valid_sig);
        assert_eq!(model_parts[2]["functionCall"]["id"], "gcall_1");
        assert_eq!(model_parts[2]["thoughtSignature"], valid_sig);
        assert_eq!(model_parts[3]["functionCall"]["id"], "gcall_2");
        assert!(
            model_parts[3].get("thoughtSignature").is_none(),
            "parallel call in same signed Gemini 3 turn must stay unsigned as returned: {model_parts:?}"
        );
        // Both tool_results merged into one user turn with functionResponse.id
        let resp_parts = contents1[2]["parts"].as_array().unwrap();
        assert_eq!(resp_parts[0]["functionResponse"]["id"], "gcall_1");
        assert_eq!(resp_parts[1]["functionResponse"]["id"], "gcall_2");

        // 2. Same provider ("google") but DIFFERENT model (gemini-2.5-pro -> gemini-3-pro-preview):
        //    signature must NOT replay; functionCall gets skip_thought_signature_validator.
        let diff_model_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "go" }] },
            {
                "role": "assistant",
                "provider": "google",
                "model": "gemini-2.5-pro",
                "content": [
                    { "type": "thinking", "text": "", "signature": valid_sig },
                    { "type": "tool_call", "id": "gcall_3", "name": "read", "arguments": { "path": "c.txt" }, "signature": valid_sig }
                ]
            },
            { "role": "tool_result", "tool_call_id": "gcall_3", "tool_name": "read", "content": [{ "type": "text", "text": "C" }] }
        ]);
        stream_with_history(&h, "google/gemini-3-pro-preview", diff_model_history, Some(read_tool_decl())).await;
        let b2 = server.requests().pop().unwrap().json();
        let m2_parts = b2["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(m2_parts.len(), 1, "different-model signed empty thinking must be dropped: {m2_parts:?}");
        assert_eq!(m2_parts[0]["thoughtSignature"], "skip_thought_signature_validator");

        // 3. Invalid base64 signature even on same provider+model: rejected -> skip_thought_signature_validator
        let bad_b64_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "go" }] },
            {
                "role": "assistant",
                "provider": "google",
                "model": "gemini-3-pro-preview",
                "content": [
                    { "type": "tool_call", "id": "gcall_4", "name": "read", "arguments": { "path": "d.txt" }, "signature": "not_valid_base64!" }
                ]
            },
            { "role": "tool_result", "tool_call_id": "gcall_4", "tool_name": "read", "content": [{ "type": "text", "text": "D" }] }
        ]);
        stream_with_history(&h, "google/gemini-3-pro-preview", bad_b64_history, Some(read_tool_decl())).await;
        let b3 = server.requests().pop().unwrap().json();
        let m3_parts = b3["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(m3_parts[0]["thoughtSignature"], "skip_thought_signature_validator");

        // 4. Legacy gemini-2.5-pro: no skip_thought_signature_validator and no functionCall/Response id
        let g2_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "go" }] },
            {
                "role": "assistant",
                "provider": "anthropic",
                "model": "claude-sonnet-5-5",
                "content": [
                    { "type": "tool_call", "id": "gcall_5", "name": "read", "arguments": { "path": "e.txt" } }
                ]
            },
            { "role": "tool_result", "tool_call_id": "gcall_5", "tool_name": "read", "content": [{ "type": "text", "text": "E" }] }
        ]);
        stream_with_history(&h, "google/gemini-2.5-pro", g2_history, Some(read_tool_decl())).await;
        let b4 = server.requests().pop().unwrap().json();
        let fc4 = &b4["contents"][1]["parts"][0]["functionCall"];
        let fr4 = &b4["contents"][2]["parts"][0]["functionResponse"];
        assert!(fc4.get("id").is_none(), "gemini-2.5 must not emit functionCall.id: {fc4}");
        assert!(fr4.get("id").is_none(), "gemini-2.5 must not emit functionResponse.id: {fr4}");
        assert!(b4["contents"][1]["parts"][0].get("thoughtSignature").is_none());

        h.shutdown().await;
    })
    .await
}

/// Ref: pi `packages/ai/src/api/openai-completions.ts:1417`, `google-shared.ts:303`;
/// Kimi `packages/core/src/llm/protocol/rules/structure.ts:45-47`.
#[tokio::test]
async fn empty_tool_result_uses_placeholder_across_all_wires() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse")), Resp::sse(fixture("anthropic-text.sse"))]);
        server.route("/compat", vec![Resp::sse(compat_events(&[compat_text("ok"), compat_stop()])), Resp::sse(compat_events(&[compat_text("ok"), compat_stop()]))]);
        server.route("/google", vec![Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse"))]);
        server.route("/openai", vec![Resp::sse(responses_text("ok"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        let empty_err_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "run" }] },
            { "role": "assistant", "content": [{ "type": "tool_call", "id": "call_1", "name": "read", "arguments": { "path": "a" } }] },
            { "role": "tool_result", "tool_call_id": "call_1", "tool_name": "read", "is_error": true, "content": [] }
        ]);
        let img_only_history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "run" }] },
            { "role": "assistant", "content": [{ "type": "tool_call", "id": "call_2", "name": "read", "arguments": { "path": "a.png" } }] },
            { "role": "tool_result", "tool_call_id": "call_2", "tool_name": "read", "is_error": false, "content": [{ "type": "image", "mime": "image/png", "data": "AAAA" }] }
        ]);

        // Anthropic
        stream_with_history(&h, "anthropic/claude-sonnet-5-5", empty_err_history.clone(), Some(read_tool_decl())).await;
        let a_empty = server.requests().pop().unwrap().json();
        assert_eq!(a_empty["messages"][2]["content"][0]["content"], "(no tool output)");
        stream_with_history(&h, "anthropic/claude-sonnet-5-5", img_only_history.clone(), Some(read_tool_decl())).await;
        let a_img = server.requests().pop().unwrap().json();
        // PROV-I1: the image is attached; nothing claims it was omitted
        assert!(a_img.to_string().contains("AAAA") && !a_img.to_string().contains("image omitted"), "{a_img}");

        // Chat Completions
        stream_with_history(&h, "deepseek/deepseek-chat", empty_err_history.clone(), Some(read_tool_decl())).await;
        let c_empty = server.requests().pop().unwrap().json();
        assert_eq!(c_empty["messages"][3]["content"], "(no tool output)");
        stream_with_history(&h, "deepseek/deepseek-chat", img_only_history.clone(), Some(read_tool_decl())).await;
        let c_img = server.requests().pop().unwrap().json();
        assert!(c_img.to_string().contains("AAAA") && !c_img.to_string().contains("image omitted"), "{c_img}");

        // Google
        stream_with_history(&h, "google/gemini-2.5-pro", empty_err_history.clone(), Some(read_tool_decl())).await;
        let g_empty = server.requests().pop().unwrap().json();
        assert_eq!(g_empty["contents"][2]["parts"][0]["functionResponse"]["response"]["error"], "(no tool output)");
        stream_with_history(&h, "google/gemini-2.5-pro", img_only_history, Some(read_tool_decl())).await;
        let g_img = server.requests().pop().unwrap().json();
        assert!(g_img.to_string().contains("AAAA") && !g_img.to_string().contains("image omitted"), "{g_img}");

        // OpenAI Responses
        stream_with_history(&h, "openai/gpt-6.1-terra", empty_err_history, Some(read_tool_decl())).await;
        let o_empty = server.requests().pop().unwrap().json();
        let fco = o_empty["input"].as_array().unwrap().iter().find(|i| i["type"] == "function_call_output").unwrap();
        assert_eq!(fco["output"], "(no tool output)");

        h.shutdown().await;
    })
    .await
}

fn chunks_to_sse(chunks_txt: &str) -> String {
    let mut sse = String::new();
    for line in chunks_txt.lines() {
        let line = line.trim();
        if !line.is_empty() {
            sse.push_str("data: ");
            sse.push_str(line);
            sse.push_str("\n\n");
        }
    }
    sse
}

/// Ref: magpie `internal/gateway/testdata/grok_reasoning_then_call.sse` (`grok-4.6-build` real recording).
#[tokio::test]
async fn magpie_grok_reasoning_then_call_fixture() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sse = third_party_fixture("magpie/grok_reasoning_then_call.sse");
        server.route("/openai", vec![Resp::sse(sse), Resp::sse(responses_text("ok"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        let first = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(first["stop_reason"], "tool_use", "{first}");
        let content = first["content"].as_array().unwrap();
        let thinking = content.iter().find(|b| b["type"] == "thinking").expect("thinking block");
        assert!(thinking["signature"].as_str().is_some_and(|s| !s.is_empty()), "{thinking}");
        let call = content.iter().find(|b| b["type"] == "tool_call").expect("tool_call block");
        assert_eq!(call["name"], "session_title");

        let history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "title" }] },
            first,
            { "role": "tool_result", "tool_call_id": call["id"], "tool_name": "session_title", "content": [{ "type": "text", "text": "ok" }] }
        ]);
        stream_with_history(&h, "openai/gpt-6.1-terra", history, None).await;
        let req = server.requests().pop().unwrap().json();
        let input = req["input"].as_array().unwrap();
        assert!(input.iter().any(|i| i["type"] == "reasoning"), "reasoning item must replay: {input:?}");
        assert!(input.iter().any(|i| i["type"] == "function_call"), "function_call must replay: {input:?}");

        h.shutdown().await;
    })
    .await
}

/// Ref: Vercel AI SDK `packages/anthropic/src/__fixtures__/{duplicate-message-start,spliced-message-start,anthropic-tool-no-args}.chunks.txt`.
#[tokio::test]
async fn vercel_ai_anthropic_edge_fixtures() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/anthropic",
            vec![
                Resp::sse(chunks_to_sse(&third_party_fixture("vercel-ai/duplicate-message-start.chunks.txt"))),
                Resp::sse(chunks_to_sse(&third_party_fixture("vercel-ai/spliced-message-start.chunks.txt"))),
                Resp::sse(chunks_to_sse(&third_party_fixture("vercel-ai/anthropic-tool-no-args.chunks.txt"))),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;

        let dup = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(dup["stop_reason"], "stop", "{dup}");
        assert_eq!(dup["content"][0]["text"], "Hello, World!");
        assert_eq!(dup["usage"]["input"], 17);
        assert_eq!(dup["usage"]["output"], 227);

        let spliced = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(spliced["stop_reason"], "tool_use", "{spliced}");
        let spliced_calls: Vec<&Value> =
            spliced["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_call").collect();
        let last_call = spliced_calls.last().expect("tool_call");
        assert_eq!(last_call["name"], "test-tool");
        assert_eq!(last_call["arguments"]["value"], "Sparkle Day");

        let no_args = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(no_args["stop_reason"], "tool_use", "{no_args}");
        assert_eq!(no_args["content"][0]["text"], "I'll update the issue list for you.");
        assert_eq!(no_args["content"][1]["name"], "updateIssueList");
        assert_eq!(no_args["content"][1]["arguments"], json!({}));

        h.shutdown().await;
    })
    .await
}

/// Minimal JS/TS object-literal to JSON converter for Kimi Code fixture `.ts` files.
fn js_literal_to_json(src: &str) -> Value {
    let mut out = String::with_capacity(src.len());
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            out.push('"');
            i += 1;
            while i < chars.len() && chars[i] != '\'' {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    out.push(chars[i]);
                    out.push(chars[i + 1]);
                    i += 2;
                } else {
                    if chars[i] == '"' {
                        out.push('\\');
                    }
                    out.push(chars[i]);
                    i += 1;
                }
            }
            out.push('"');
            i += 1;
        } else if c == '"' {
            out.push('"');
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    out.push(chars[i]);
                    out.push(chars[i + 1]);
                    i += 2;
                } else {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            out.push('"');
            i += 1;
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] == ':' {
                out.push('"');
                out.push_str(&ident);
                out.push('"');
            } else {
                out.push_str(&ident);
            }
        } else if c == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                i += 1;
            } else {
                out.push(c);
                i += 1;
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("failed to parse JS literal: {e}\n{out}"))
}

fn extract_ts_const_block(ts: &str, const_name: &str) -> String {
    let needle = format!("const {const_name} = ");
    let start = ts.find(&needle).unwrap_or_else(|| panic!("missing `{needle}`")) + needle.len();
    let rest = &ts[start..];
    let mut depth = 0i32;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut prev = '\0';
    for (idx, ch) in rest.char_indices() {
        if ch == '\'' && !in_dq && prev != '\\' {
            in_sq = !in_sq;
        } else if ch == '"' && !in_sq && prev != '\\' {
            in_dq = !in_dq;
        } else if !in_sq && !in_dq {
            if ch == '{' || ch == '[' {
                depth += 1;
            } else if ch == '}' || ch == ']' {
                depth -= 1;
                if depth == 0 {
                    return rest[..=idx].to_string();
                }
            }
        }
        prev = ch;
    }
    panic!("unterminated `{const_name}` block");
}

/// Ref: Google Gemini thoughtSignature docs & pi `test/google-shared-signed-empty-blocks.test.ts`:
/// SSE -> next request roundtrip preserves signed empty text/thinking part boundaries and
/// parallel functionCall signatures (1st signed, 2nd unsigned as returned).
#[tokio::test]
async fn google_gemini3_sse_roundtrip_preserves_signed_empty_part_boundary() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let valid_sig = "AAAAAAAAAAAAAAAAAAAAAA==";
        let sse = [
            format!(
                "data: {}\n\n",
                json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [{ "text": "", "thoughtSignature": valid_sig }] }
                    }]
                })
            ),
            format!(
                "data: {}\n\n",
                json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [
                            { "text": "Running tools." },
                            { "functionCall": { "id": "p1", "name": "read", "args": { "path": "a.txt" } }, "thoughtSignature": valid_sig },
                            { "functionCall": { "id": "p2", "name": "read", "args": { "path": "b.txt" } } }
                        ] },
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": { "promptTokenCount": 20, "candidatesTokenCount": 10 }
                })
            ),
        ]
        .join("");
        server.route("/google", vec![Resp::sse(sse), Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        let first = ask(&h, "google/gemini-3-pro-preview").await;
        assert_eq!(first["stop_reason"], "tool_use", "{first}");
        let content = first["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "");
        assert_eq!(content[0]["signature"], valid_sig);
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "Running tools.");
        assert!(content[1].get("signature").is_none(), "second text part must stay separate & unsigned: {content:?}");

        let history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "go" }] },
            first,
            { "role": "tool_result", "tool_call_id": "p1", "tool_name": "read", "content": [{ "type": "text", "text": "A" }] },
            { "role": "tool_result", "tool_call_id": "p2", "tool_name": "read", "content": [{ "type": "text", "text": "B" }] }
        ]);
        stream_with_history(&h, "google/gemini-3-pro-preview", history, Some(read_tool_decl())).await;
        let req = server.requests().pop().unwrap().json();
        let parts = req["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 4, "signed empty text, normal text, and 2 parallel calls must all keep separate boundaries: {parts:?}");
        assert_eq!(parts[0]["text"], "");
        assert_eq!(parts[0]["thoughtSignature"], valid_sig);
        assert_eq!(parts[1]["text"], "Running tools.");
        assert!(parts[1].get("thoughtSignature").is_none());
        assert_eq!(parts[2]["functionCall"]["id"], "p1");
        assert_eq!(parts[2]["thoughtSignature"], valid_sig);
        assert_eq!(parts[3]["functionCall"]["id"], "p2");
        assert!(parts[3].get("thoughtSignature").is_none(), "2nd parallel call must remain unsigned: {parts:?}");

        h.shutdown().await;
    })
    .await
}

fn google_sse(chunks: &[Value]) -> String {
    chunks.iter().map(|c| format!("data: {c}\n\n")).collect()
}

/// Ref: pi `packages/ai/test/google-thinking-signature.test.ts:23` (later deltas omit the
/// signature) and `src/api/google-shared.ts:135` (never merge signatures across parts); Google
/// thought-signature docs (keep each signature on its own part). Multi-chunk SSE -> next request.
#[tokio::test]
async fn google_gemini3_sse_roundtrip_keeps_streamed_thinking_and_same_signature_parts_apart() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let (s1, s2) = ("AAAAAAAAAAAAAAAAAAAAAA==", "BBBBBBBBBBBBBBBBBBBBBB==");
        let part = |p: Value| json!({ "candidates": [{ "content": { "role": "model", "parts": [p] } }] });
        let sse = google_sse(&[
            // signed first thinking delta, unsigned continuation (pi: signature only on the first)
            part(json!({ "text": "one ", "thought": true, "thoughtSignature": s1 })),
            part(json!({ "text": "two", "thought": true })),
            // a signature-only empty part, then an independent part carrying the same signature
            part(json!({ "text": "", "thoughtSignature": s2 })),
            part(json!({ "text": "Answer", "thoughtSignature": s2 })),
            part(json!({ "text": " more" })),
            // a further independent signed part, again with the same opaque value
            json!({
                "candidates": [{ "content": { "role": "model", "parts": [{ "text": "Again", "thoughtSignature": s2 }] }, "finishReason": "STOP" }],
                "usageMetadata": { "promptTokenCount": 5, "candidatesTokenCount": 5 }
            }),
        ]);
        server.route("/google", vec![Resp::sse(sse), Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        let first = ask(&h, "google/gemini-3-pro-preview").await;
        let history = json!([
            { "role": "user", "content": [{ "type": "text", "text": "go" }] },
            first,
            { "role": "user", "content": [{ "type": "text", "text": "next" }] }
        ]);
        stream_with_history(&h, "google/gemini-3-pro-preview", history, None).await;
        let req = server.requests().pop().unwrap().json();
        assert_eq!(
            req["contents"][1]["parts"],
            json!([
                { "text": "one two", "thought": true, "thoughtSignature": s1 },
                { "text": "", "thoughtSignature": s2 },
                { "text": "Answer more", "thoughtSignature": s2 },
                { "text": "Again", "thoughtSignature": s2 }
            ]),
            "streamed thinking must survive replay and same-signature parts must stay separate"
        );

        h.shutdown().await;
    })
    .await
}

/// Google: the first function call of each step must carry a signature; a signature on a text
/// or thinking part does not stand in for it (thought-signatures docs, function calling
/// "parallel" example: first call signed, later ones as returned).
#[tokio::test]
async fn google_gemini3_first_function_call_gets_fallback_even_when_other_parts_are_signed() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/google", vec![Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let sig = "AAAAAAAAAAAAAAAAAAAAAA==";
        let later = "CCCCCCCCCCCCCCCCCCCCCC==";
        let call = |id: &str, s: Option<&str>| {
            let mut c = json!({ "type": "tool_call", "id": id, "name": "read", "arguments": { "path": id } });
            if let Some(s) = s {
                c["signature"] = json!(s);
            }
            c
        };
        let result = |id: &str| json!({ "role": "tool_result", "tool_call_id": id, "tool_name": "read", "content": [{ "type": "text", "text": "ok" }] });
        let cases = [
            // signed text, unsigned first call
            (json!([{ "type": "text", "text": "Reading.", "signature": sig }, call("c1", None)]), vec!["skip_thought_signature_validator"]),
            // unsigned first call, signed later parallel call
            (json!([call("c1", None), call("c2", Some(later))]), vec!["skip_thought_signature_validator", later]),
        ];
        for (content, want) in cases {
            let mut history = vec![
                json!({ "role": "user", "content": [{ "type": "text", "text": "go" }] }),
                json!({ "role": "assistant", "provider": "google", "model": "gemini-3-pro-preview", "content": content }),
            ];
            for id in ["c1", "c2"].iter().take(want.len()) {
                history.push(result(id));
            }
            stream_with_history(&h, "google/gemini-3-pro-preview", json!(history), Some(read_tool_decl())).await;
            let req = server.requests().pop().unwrap().json();
            let sigs: Vec<&str> = req["contents"][1]["parts"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p.get("functionCall").is_some())
                .map(|p| p["thoughtSignature"].as_str().unwrap_or("<none>"))
                .collect();
            assert_eq!(sigs, want, "{req}");
        }

        h.shutdown().await;
    })
    .await
}

/// Ref: Kimi Code `packages/core/test/llm/google-genai/fixtures/decode/{function-call,text-and-thought-signatures}.ts`
/// (decode fixtures parsed from disk at test runtime) & `encode/{gemini-3-signatures-and-media,gemini-2-tool-history}.ts`
/// (encode scenarios ported by hand, see below).
#[tokio::test]
async fn kimi_google_genai_fixtures_decode_and_encode() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        let fc_ts = third_party_fixture("kimi-code/function-call.ts");
        let fc_resp = js_literal_to_json(&extract_ts_const_block(&fc_ts, "response"));

        let ts_ts = third_party_fixture("kimi-code/text-and-thought-signatures.ts");
        let ts_usage = extract_ts_const_block(&ts_ts, "usageMetadata");
        let ts_resp_raw = extract_ts_const_block(&ts_ts, "response")
            .replace("usageMetadata,", &format!("usageMetadata: {ts_usage},"));
        let ts_resp = js_literal_to_json(&ts_resp_raw);

        server.route(
            "/google",
            vec![
                Resp::sse(format!("data: {fc_resp}\n\n")),
                Resp::sse(format!("data: {ts_resp}\n\n")),
                Resp::sse(fixture("google.sse")),
                Resp::sse(fixture("google.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;

        let fc_msg = ask(&h, "google/gemini-3-pro-preview").await;
        assert_eq!(fc_msg["stop_reason"], "tool_use", "{fc_msg}");
        assert_eq!(fc_msg["content"][0]["id"], "native-call");
        assert_eq!(fc_msg["content"][0]["signature"], "sig-tool");

        let ts_msg = ask(&h, "google/gemini-3-pro-preview").await;
        assert_eq!(ts_msg["stop_reason"], "stop", "{ts_msg}");
        assert_eq!(ts_msg["usage"]["input"], 8);
        assert_eq!(ts_msg["usage"]["cache_read"], 2);
        assert_eq!(ts_msg["usage"]["output"], 3);
        assert_eq!(ts_msg["content"][0]["signature"], "sig-text");
        assert_eq!(ts_msg["content"][1]["type"], "thinking");
        assert_eq!(ts_msg["content"][1]["signature"], "sig-think");

        // Encode cases are ported scenarios, not fixture-driven: Kimi's message model
        // (toolCalls/extras/rawId, tool-result media) has no 1:1 mare shape and its image parts
        // belong to PROV-I1, so the call/signature/id expectations of
        // encode/gemini-3-signatures-and-media.ts:11 and encode/gemini-2-tool-history.ts are
        // restated here by hand.
        // Encode Gemini 3: native-call with base64 signature preserves id & signature
        let g3_hist = json!([
            { "role": "user", "content": [{ "type": "text", "text": "weather" }] },
            { "role": "assistant", "provider": "google", "model": "gemini-3-pro-preview", "content": [
                { "type": "tool_call", "id": "native-call", "name": "weather", "arguments": { "city": "sf" }, "signature": "c2lnLXRvb2w=" }
            ] },
            { "role": "tool_result", "tool_call_id": "native-call", "tool_name": "weather", "content": [{ "type": "text", "text": "sunny" }] }
        ]);
        stream_with_history(&h, "google/gemini-3-pro-preview", g3_hist, None).await;
        let g3_req = server.requests().pop().unwrap().json();
        assert_eq!(g3_req["contents"][1]["parts"][0]["functionCall"]["id"], "native-call");
        assert_eq!(g3_req["contents"][1]["parts"][0]["thoughtSignature"], "c2lnLXRvb2w=");
        assert_eq!(g3_req["contents"][2]["parts"][0]["functionResponse"]["id"], "native-call");

        // Encode Gemini 2.5 (from gemini-2-tool-history.ts): no id, no skip_thought_signature_validator
        let g2_hist = json!([
            { "role": "user", "content": [{ "type": "text", "text": "weather" }] },
            { "role": "assistant", "provider": "google", "model": "gemini-2.5-flash", "content": [
                { "type": "tool_call", "id": "local_call", "name": "weather", "arguments": {} }
            ] },
            { "role": "tool_result", "tool_call_id": "local_call", "tool_name": "weather", "content": [{ "type": "text", "text": "sunny" }] }
        ]);
        stream_with_history(&h, "google/gemini-2.5-flash", g2_hist, None).await;
        let g2_req = server.requests().pop().unwrap().json();
        assert!(g2_req["contents"][1]["parts"][0]["functionCall"].get("id").is_none());
        assert!(g2_req["contents"][2]["parts"][0]["functionResponse"].get("id").is_none());
        assert!(g2_req["contents"][1]["parts"][0].get("thoughtSignature").is_none());

        h.shutdown().await;
    })
    .await
}

/// Gemini `functionCall` without `args` must parse `arguments` as `{}` (matching Anthropic
/// `tool_use`), not `null`, so zero-arg tool calls do not fail object validation or replay as null.
#[tokio::test]
async fn gemini_zero_arg_function_call_defaults_arguments_to_empty_object() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sse = format!(
            "data: {}\n\n",
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{ "functionCall": { "name": "read_theme" } }]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": { "promptTokenCount": 10, "candidatesTokenCount": 5 }
            })
        );
        server.route("/google", vec![Resp::sse(sse)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let msg = ask(&h, "google/gemini-2.5-pro").await;
        assert_eq!(msg["stop_reason"], "tool_use", "{msg}");
        let calls: Vec<&Value> =
            msg["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_call").collect();
        assert_eq!(calls.len(), 1, "{msg}");
        assert_eq!(calls[0]["name"], "read_theme");
        assert_eq!(calls[0]["arguments"], json!({}), "got {:?}", calls[0]["arguments"]);
        assert!(calls[0].get("parse_error").is_none() || calls[0]["parse_error"].is_null(), "{msg}");

        h.shutdown().await;
    })
    .await
}
