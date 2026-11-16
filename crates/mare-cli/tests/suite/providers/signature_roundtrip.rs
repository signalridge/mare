//! Signatures and sealed reasoning go from the stream into the next request (provider corpus
//! P0 #5): the request carrying a tool result replays, verbatim and before the call they belong
//! to, what the model sealed while making that call — Anthropic's thinking signature (assembled
//! from `signature_delta` pieces) and `redacted_thinking` data, Google's `thoughtSignature` on
//! the `functionCall`, a Responses reasoning item's `encrypted_content`. The existing checks
//! cover each half alone: protocol_quirks.rs encodes hand-written history, wires.rs decodes.

use super::reasoning::ROUND_TRIP;
use super::*;

/// Anthropic: a thinking block whose signature arrives in two `signature_delta` pieces, a
/// `redacted_thinking` block, then the `read` call.
fn anthropic_sealed_call() -> String {
    [
        json!({ "type": "message_start", "message": { "id": "msg_s", "role": "assistant", "content": [],
            "usage": { "input_tokens": 10, "output_tokens": 1 } } }),
        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "thinking", "thinking": "", "signature": "" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "thinking_delta", "thinking": "Need the file." } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "signature_delta", "signature": "SIG-PART-A" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "signature_delta", "signature": "SIG-PART-B" } }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({ "type": "content_block_start", "index": 1, "content_block": { "type": "redacted_thinking", "data": "REDACTED-DATA" } }),
        json!({ "type": "content_block_stop", "index": 1 }),
        json!({ "type": "content_block_start", "index": 2, "content_block": { "type": "tool_use", "id": "toolu_s", "name": "read", "input": {} } }),
        json!({ "type": "content_block_delta", "index": 2, "delta": { "type": "input_json_delta", "partial_json": "{\"path\":\"src/main.rs\"}" } }),
        json!({ "type": "content_block_stop", "index": 2 }),
        json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 30 } }),
        json!({ "type": "message_stop" }),
    ]
    .iter()
    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
    .collect()
}

fn anthropic_text(text: &str) -> String {
    [
        json!({ "type": "message_start", "message": { "id": "msg_t", "role": "assistant", "content": [],
            "usage": { "input_tokens": 10, "output_tokens": 1 } } }),
        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": text } }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 1 } }),
        json!({ "type": "message_stop" }),
    ]
    .iter()
    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
    .collect()
}

fn position(items: &[Value], what: &str, pred: impl Fn(&Value) -> bool) -> Result<usize, String> {
    items.iter().position(pred).ok_or_else(|| format!("no {what} in {}", Value::Array(items.to_vec())))
}

/// The second request of a tool round per wire; each check names what is missing or misplaced.
/// All wires run before the verdict.
#[tokio::test]
async fn sealed_reasoning_from_the_stream_is_replayed_before_its_call() {
    let mut problems = Vec::new();
    for wire in ["anthropic", "google", "responses"] {
        local(async {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let (route, model) = match wire {
                "anthropic" => {
                    server.route("/anthropic", vec![Resp::sse(anthropic_sealed_call()), Resp::sse(anthropic_text("done"))]);
                    ("/anthropic", "anthropic/claude-sonnet-5-5")
                }
                "google" => {
                    let done = format!(
                        "data: {}\n\n",
                        json!({ "candidates": [{ "content": { "role": "model", "parts": [{ "text": "done" }] }, "finishReason": "STOP" }] })
                    );
                    server.route("/google", vec![Resp::sse(fixture("google.sse")), Resp::sse(done)]);
                    ("/google", "google/gemini-2.5-pro")
                }
                _ => {
                    server.route("/openai", vec![Resp::sse(fixture("openai-responses.sse")), Resp::sse(responses_text("done"))]);
                    ("/openai", "openai/gpt-6.1-terra")
                }
            };
            let h = provider_host(&mut env, &server, json!({ "plugins": { "provider-openai": { "transport": "http" } } })).await;
            h.lua().load(ROUND_TRIP).into_function().unwrap().call_async::<()>(model).await.unwrap();
            h.shutdown().await;
            let reqs = server.requests();
            if reqs.len() != 2 || server.count(route) != 2 {
                problems.push(format!("{wire}: {} requests", reqs.len()));
                return;
            }
            let req = reqs[1].json();
            let check = || -> Result<(), String> {
                match wire {
                    "anthropic" => {
                        let msgs = req["messages"].as_array().cloned().unwrap_or_default();
                        let asst = msgs.iter().find(|m| m["role"] == "assistant").ok_or("no assistant message")?;
                        let content = asst["content"].as_array().cloned().unwrap_or_default();
                        let thinking = position(&content, "thinking with the assembled signature", |b| {
                            b["type"] == "thinking" && b["signature"] == "SIG-PART-ASIG-PART-B"
                        })?;
                        let redacted = position(&content, "redacted_thinking", |b| {
                            b["type"] == "redacted_thinking" && b["data"] == "REDACTED-DATA"
                        })?;
                        let call = position(&content, "tool_use", |b| b["type"] == "tool_use" && b["id"] == "toolu_s")?;
                        if !(thinking < redacted && redacted < call) {
                            return Err(format!("order thinking {thinking} / redacted {redacted} / call {call}"));
                        }
                    }
                    "google" => {
                        let contents = req["contents"].as_array().cloned().unwrap_or_default();
                        let parts: Vec<Value> = contents
                            .iter()
                            .filter(|c| c["role"] == "model")
                            .flat_map(|c| c["parts"].as_array().cloned().unwrap_or_default())
                            .collect();
                        let call = position(&parts, "functionCall", |p| p.get("functionCall").is_some())?;
                        if parts[call]["thoughtSignature"] != "sig123" {
                            return Err(format!("the functionCall lost its thoughtSignature: {}", parts[call]));
                        }
                    }
                    _ => {
                        let input = req["input"].as_array().cloned().unwrap_or_default();
                        let reasoning = position(&input, "reasoning item with its encrypted_content", |i| {
                            i["type"] == "reasoning" && i["encrypted_content"] == "enc123"
                        })?;
                        let call = position(&input, "function_call", |i| i["type"] == "function_call" && i["call_id"] == "call_abc")?;
                        if reasoning > call {
                            return Err(format!("reasoning {reasoning} after its call {call}"));
                        }
                    }
                }
                Ok(())
            };
            if let Err(e) = check() {
                problems.push(format!("{wire}: {e}"));
            }
        })
        .await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
