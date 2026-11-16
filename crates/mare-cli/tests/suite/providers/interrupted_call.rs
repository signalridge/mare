//! An abort while a tool call's arguments are half-streamed (agent-loop corpus P0 #3;
//! deepseek-harness packages/core/agent-loop/tests/cancel.spec.ts:699): the history mare sends
//! next has no trace of the unfinished call — dropped whole, as dsh requires: its arguments
//! were never complete, so replaying it (even answered) would show a call the model never
//! finished — and the text the model completed before it is kept.

use super::*;
use crate::common::aimock;

/// The stream up to `{"pa` of a `read` call's arguments, after a complete text block.
fn half_call(wire: &str) -> String {
    match wire {
        "anthropic" => [
            json!({ "type": "message_start", "message": { "id": "m1", "type": "message", "role": "assistant",
                "content": [], "usage": { "input_tokens": 5, "output_tokens": 1 } } }),
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "LEAD-TEXT" } }),
            json!({ "type": "content_block_stop", "index": 0 }),
            json!({ "type": "content_block_start", "index": 1, "content_block": {
                "type": "tool_use", "id": "toolu_half", "name": "read", "input": {} } }),
            json!({ "type": "content_block_delta", "index": 1, "delta": { "type": "input_json_delta", "partial_json": "{\"pa" } }),
        ]
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect(),
        _ => [
            json!({ "type": "response.created", "response": { "id": "resp_h" } }),
            json!({ "type": "response.output_item.added", "output_index": 0, "item": {
                "id": "msg_h", "type": "message", "role": "assistant", "content": [] } }),
            json!({ "type": "response.output_text.delta", "item_id": "msg_h", "delta": "LEAD-TEXT" }),
            json!({ "type": "response.output_item.done", "output_index": 0, "item": { "id": "msg_h", "type": "message",
                "role": "assistant", "content": [{ "type": "output_text", "text": "LEAD-TEXT", "annotations": [] }] } }),
            json!({ "type": "response.output_item.added", "output_index": 1, "item": {
                "id": "fc_h", "type": "function_call", "call_id": "call_half", "name": "read", "arguments": "" } }),
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_h", "delta": "{\"pa" }),
        ]
        .into_iter()
        .map(responses_event)
        .collect(),
    }
}

/// Both wires: the first response streams a complete text and the first bytes of a call's
/// arguments (`{"pa`), then stays silent. Barrier: the agent's activity snapshot shows that call
/// streaming with exactly those raw arguments, so the parser has consumed the fragment (the
/// stream event itself may still sit in the coalescer). Then the user aborts and prompts again.
/// The second request must pair every call, carry no trace of the half call and keep the text.
/// All wires run before the verdict.
#[tokio::test]
async fn abort_mid_tool_arguments_leaves_no_dangling_call_and_keeps_the_text_before_it() {
    let mut problems = Vec::new();
    for (wire, route, model) in
        [("anthropic", "/anthropic", "anthropic/claude-sonnet-5-5"), ("responses", "/openai", "openai/gpt-6.1-terra")]
    {
        local(async {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let body = half_call(wire);
            let answer = if wire == "anthropic" {
                [
                    json!({ "type": "message_start", "message": { "id": "m2", "type": "message", "role": "assistant",
                        "content": [], "usage": { "input_tokens": 5, "output_tokens": 1 } } }),
                    json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
                    json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "ok" } }),
                    json!({ "type": "content_block_stop", "index": 0 }),
                    json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 1 } }),
                    json!({ "type": "message_stop" }),
                ]
                .iter()
                .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
                .collect()
            } else {
                responses_text("ok")
            };
            // wire_server: b — silent in the middle of a call's arguments
            server.route(route, vec![Resp::sse(body.clone()).stall(body.len(), 600_000), Resp::sse(answer)]);
            let h = provider_host(
                &mut env,
                &server,
                json!({ "model": model, "plugins": { "provider-openai": { "transport": "http" } } }),
            )
            .await;
            global(&h, "AGENT", h.service_table("agent").unwrap());
            let run = {
                let h = h.clone();
                tokio::task::spawn_local(async move { h.prompt("go", json!({})).await.unwrap() })
            };
            // barrier: the parser consumed the fragment — the activity snapshot holds the
            // streaming call with exactly `{"pa` as its raw arguments
            let consumed = r#"for _, b in ipairs(AGENT:activity(nil).streaming or {}) do
                                  if b.type == "tool_call" and b.raw_arguments == '{"pa' then return true end
                              end
                              return false"#;
            wait_until(30, "the parser to consume the argument fragment", || {
                let h = h.clone();
                async move { eval::<bool>(&h, consumed).await }
            })
            .await;
            h.abort().await.unwrap();
            let res = tokio::time::timeout(std::time::Duration::from_secs(10), run).await.unwrap().unwrap();
            assert_eq!(res["error"], "aborted", "{wire}: {res}");
            let next = h.prompt("again", json!({})).await.unwrap();
            h.shutdown().await;
            let reqs = server.requests();
            if reqs.len() != 2 || next["text"] != "ok" {
                problems.push(format!("{wire}: {} requests, follow-up {next}", reqs.len()));
                return;
            }
            let req = reqs[1].json();
            let wrapped = json!({ "url": route, "json": req });
            if let Err(e) = std::panic::catch_unwind(|| aimock::assert_tool_pairs(wire, &wrapped["json"], &[])) {
                let msg = e.downcast_ref::<String>().cloned().unwrap_or_default();
                problems.push(format!("{wire}: dangling call in the next request: {}", msg.lines().next().unwrap_or("")));
            }
            let half = if wire == "anthropic" { "toolu_half" } else { "call_half" };
            if req.to_string().contains(half) {
                problems.push(format!("{wire}: the half call {half} is still in the next request"));
            }
            if !req.to_string().contains("LEAD-TEXT") {
                problems.push(format!("{wire}: the completed text before the half call was dropped"));
            }
        })
        .await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
