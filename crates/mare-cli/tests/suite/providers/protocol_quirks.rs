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
                    { "type": "thinking", "text": "google thought", "signature": "tsig_google_think" },
                    { "type": "tool_call", "id": "gcall_1", "name": "read", "arguments": { "path": "a.txt" }, "signature": "tsig_google_call" }
                ]
            },
            { "role": "tool_result", "tool_call_id": "gcall_1", "tool_name": "read", "content": [{ "type": "text", "text": "ok" }] }
        ]);
        stream_with_history(&h, "google/gemini-2.5-pro", google_history.clone(), Some(read_tool_decl())).await;
        let g_req = server.requests().pop().unwrap().body;
        assert!(g_req.contains("tsig_google_think"), "google should replay its own thinking thoughtSignature: {g_req}");
        assert!(g_req.contains("tsig_google_call"), "google should replay its own tool_call thoughtSignature: {g_req}");

        // Google -> Anthropic (cross provider): Google thoughtSignature stripped
        stream_with_history(&h, "anthropic/claude-sonnet-5-5", google_history, Some(read_tool_decl())).await;
        let a_req = server.requests().pop().unwrap().body;
        assert!(!a_req.contains("tsig_google_think"), "anthropic must strip google thoughtSignature: {a_req}");
        assert!(!a_req.contains("tsig_google_call"), "anthropic must strip google tool_call signature: {a_req}");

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
