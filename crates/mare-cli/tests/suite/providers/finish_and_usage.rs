//! Finish reason handling, usage edge cases, and Google `partialArgs`/`willContinue` assembly
//! (PROV-W2).

use super::*;
use crate::suite::tui::Term;

/// Compat finish reasons: `error` is a retryable server error; `sensitive`,
/// `data_inspection_failed`, `DataInspectionFailed`, and `censorship_blocked` map to `filtered`;
/// unknown finish reasons map to `error` with `raw_stop_reason` rather than silently becoming `stop`.
#[tokio::test]
async fn compat_finish_reasons_error_filtered_and_unknown_never_become_stop() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let make_stream = |reason: &str| {
            compat_events(&[compat_text("partial"), json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]})])
        };

        let make_error_with_usage = compat_events(&[
            compat_text("partial"),
            json!({
                "choices": [{"index": 0, "delta": {}, "finish_reason": "error"}],
                "usage": {"prompt_tokens": 7, "completion_tokens": 2}
            }),
        ]);

        server.route(
            "/compat",
            vec![
                Resp::sse(make_error_with_usage),
                Resp::sse(make_stream("sensitive")),
                Resp::sse(make_stream("data_inspection_failed")),
                Resp::sse(make_stream("DataInspectionFailed")),
                Resp::sse(make_stream("censorship_blocked")),
                Resp::sse(make_stream("insufficient_system_resource")),
            ],
        );

        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let err_msg = stream(&h, "compat/chat-model").await;
        assert_eq!(err_msg["stop_reason"], "error", "{err_msg}");
        assert_eq!(err_msg["error_kind"], "server", "{err_msg}");
        assert_eq!(err_msg["usage"]["input"], 7, "usage must be preserved on finish_reason=error: {err_msg}");
        assert_eq!(err_msg["usage"]["output"], 2, "{err_msg}");

        for reason in ["sensitive", "data_inspection_failed", "DataInspectionFailed", "censorship_blocked"] {
            let msg = stream(&h, "compat/chat-model").await;
            assert_eq!(msg["stop_reason"], "filtered", "{reason}: {msg}");
            assert_eq!(msg["raw_stop_reason"], reason, "{reason}: {msg}");
            assert!(msg["error"].is_string(), "{reason}: {msg}");
        }

        let unknown = stream(&h, "compat/chat-model").await;
        assert_eq!(unknown["stop_reason"], "error", "{unknown}");
        assert_eq!(unknown["raw_stop_reason"], "insufficient_system_resource", "{unknown}");
        assert_eq!(unknown["error"], "Provider finish_reason: insufficient_system_resource", "{unknown}");
        h.shutdown().await;
    })
    .await
}

/// OpenAI-compatible Chat refusals:
/// - streamed `delta.refusal` chunks with `finish_reason: "stop"` preserve refusal text and map to `filtered`
/// - non-streamed `message.refusal` JSON body with `finish_reason: "stop"` preserves refusal text and maps to `filtered`
/// - `finish_reason: "refusal"` maps to `filtered` with `raw_stop_reason: "refusal"`
#[tokio::test]
async fn compat_refusals_streamed_non_streamed_and_finish_reason_refusal() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        let streamed_refusal = compat_events(&[
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":null,"refusal":"I cannot "},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"refusal":"assist with that."},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":6}}),
        ]);
        let non_streamed_refusal = json!({
            "id": "chatcmpl-refusal-1",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "refusal": "Sorry, I can't fulfill that request."
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 9, "completion_tokens": 7}
        })
        .to_string();
        let finish_reason_refusal = compat_events(&[
            json!({"choices":[{"index":0,"delta":{"refusal":"Blocked by policy."},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"refusal"}]}),
        ]);
        let finish_reason_refusal_no_text = compat_events(&[
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"refusal"}]}),
        ]);

        server.route(
            "/compat",
            vec![
                Resp::sse(streamed_refusal),
                Resp::status(200, &non_streamed_refusal),
                Resp::sse(finish_reason_refusal),
                Resp::sse(finish_reason_refusal_no_text),
            ],
        );

        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let m1 = stream(&h, "compat/chat-model").await;
        assert_eq!(m1["stop_reason"], "filtered", "{m1}");
        assert_eq!(m1["raw_stop_reason"], "stop", "{m1}");
        assert_eq!(text_of(&m1), "I cannot assist with that.", "{m1}");
        assert_eq!(m1["error"], "I cannot assist with that.", "{m1}");
        assert_eq!(m1["usage"]["input"], 12, "{m1}");
        assert_eq!(m1["usage"]["output"], 6, "{m1}");

        let m2 = stream(&h, "compat/chat-model").await;
        assert_eq!(m2["stop_reason"], "filtered", "{m2}");
        assert_eq!(m2["raw_stop_reason"], "stop", "{m2}");
        assert_eq!(text_of(&m2), "Sorry, I can't fulfill that request.", "{m2}");
        assert_eq!(m2["error"], "Sorry, I can't fulfill that request.", "{m2}");
        assert_eq!(m2["usage"]["input"], 9, "{m2}");
        assert_eq!(m2["usage"]["output"], 7, "{m2}");

        let m3 = stream(&h, "compat/chat-model").await;
        assert_eq!(m3["stop_reason"], "filtered", "{m3}");
        assert_eq!(m3["raw_stop_reason"], "refusal", "{m3}");
        assert_eq!(text_of(&m3), "Blocked by policy.", "{m3}");
        assert_eq!(m3["error"], "Blocked by policy.", "{m3}");

        let m4 = stream(&h, "compat/chat-model").await;
        assert_eq!(m4["stop_reason"], "filtered", "{m4}");
        assert_eq!(m4["raw_stop_reason"], "refusal", "{m4}");
        assert!(m4["error"].as_str().is_some_and(|e| e.contains("refusal")), "{m4}");

        h.shutdown().await;
    })
    .await
}

/// End-to-end TUI display of OpenAI-compatible refusals (`delta.refusal` text and notice on empty
/// `finish_reason = "refusal"`).
#[tokio::test]
async fn compat_refusal_displays_text_and_notice_end_to_end() {
    crate::suite::tui::local(async {
        let mut env = TestEnv::new().await;
        env.set_var("COMPAT_API_KEY", "test-compat");
        let server = MockServer::start().await;

        let streamed_refusal = compat_events(&[
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":null,"refusal":"I cannot "},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"refusal":"assist with that."},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":6}}),
        ]);
        let finish_reason_refusal_no_text = compat_events(&[
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"refusal"}]}),
        ]);
        server.route("/compat", vec![Resp::sse(streamed_refusal), Resp::sse(finish_reason_refusal_no_text)]);

        let cfg = json!({
            "model": "compat/chat-model",
            "providers": {
                "compat": {
                    "wire": "openai-chat",
                    "base_url": format!("{}/compat", server.base),
                    "api_key_env": "COMPAT_API_KEY",
                    "list_models": false,
                    "models": [{ "model_id": "chat-model", "context_window": 128000, "max_output": 8192 }],
                },
            },
            "plugins": { "llm": { "retries": 0, "retry_base_ms": 1 } },
        });
        let mut t = Term::in_env(env, json!([]), cfg, json!({}), 100, 24).await;
        t.submit("first decline prompt").await;
        t.until_vt("streamed refusal text rendered in TUI", |t| {
            !t.vt.busy() && t.screen().contains("I cannot assist with that.")
        })
        .await;

        t.vt.dismiss_notices();
        t.step().await;

        t.submit("empty decline prompt").await;
        t.until_vt("empty finish_reason=refusal warning notice displayed", |t| {
            !t.vt.busy() && t.screen().contains("the model output was filtered (refusal)")
        })
        .await;
        assert_eq!(server.count("/compat"), 2, "refusals must not be retried");
        t.vt.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_267_zai_context_window_stop_reasons_route_to_overflow_recovery() {
    local(async {
        // 1) Anthropic wire: stop_reason = "model_context_window_exceeded"
        {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let overflow_sse = sse_events(&[
                json!({"type": "message_start", "message": {"id": "msg_ov", "type": "message", "role": "assistant", "content": [], "model": "claude-sonnet-5-5", "stop_reason": null, "usage": {"input_tokens": 500, "output_tokens": 1}}}),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "partial"}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "message_delta", "delta": {"stop_reason": "model_context_window_exceeded"}, "usage": {"output_tokens": 10}}),
                json!({"type": "message_stop"}),
            ]);
            let ok_sse = fixture("anthropic-text.sse");
            server.route("/anthropic", vec![Resp::sse(overflow_sse), Resp::sse(ok_sse)]);
            let h = provider_host(
                &mut env,
                &server,
                json!({
                    "model": "anthropic/claude-sonnet-5-5",
                    "plugins": { "llm": { "retries": 0 } }
                }),
            )
            .await;
            expose(&h);
            exec(
                &h,
                r#"COMPACTED = 0
                C.cordis:on("compact/overflow", function() COMPACTED = COMPACTED + 1 return { handled = true, succeeded = true, res = { status = "compacted", tokens_before = 0, tokens_after = 0 } } end, { prepend = true })"#,
            )
            .await;
            let result = h.prompt("go", json!({})).await.unwrap();
            let compacted: i64 = eval(&h, "return COMPACTED").await;
            let count = server.count("/anthropic");
            h.shutdown().await;
            assert_eq!(
                compacted, 1,
                "Anthropic stop_reason=model_context_window_exceeded must trigger overflow recovery: {result}"
            );
            assert!(result["error"].is_null(), "expected recovered turn without error: {result}");
            assert_eq!(result["text"], "All done.", "expected recovered final text: {result}");
            assert_eq!(count, 2, "expected 1 overflow request + 1 retry after compaction: {result}");
        }
    })
    .await
}

#[tokio::test]
async fn repro_267_compat_model_context_window_exceeded_classifies_as_context_overflow() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let overflow_sse = compat_events(&[
            compat_text("partial"),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"model_context_window_exceeded"}],"usage":{"prompt_tokens":500,"completion_tokens":10}}),
        ]);
        server.route("/compat", vec![Resp::sse(overflow_sse)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;
        let msg = stream(&h, "compat/chat-model").await;
        h.shutdown().await;
        assert_eq!(
            msg["error_kind"], "context_overflow",
            "Chat finish_reason=model_context_window_exceeded must classify as context_overflow, not malformed_response: {msg}"
        );
        assert_eq!(msg["stop_reason"], "error", "{msg}");
        assert_eq!(msg["raw_stop_reason"], "model_context_window_exceeded", "{msg}");
    })
    .await
}

#[tokio::test]
async fn compat_model_context_window_exceeded_routes_to_overflow_recovery_while_length_stays_length() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let overflow_sse = compat_events(&[
            compat_text("partial"),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"model_context_window_exceeded"}],"usage":{"prompt_tokens":500,"completion_tokens":10}}),
        ]);
        let ok_sse = compat_events(&[
            compat_text("recovered"),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":5}}),
        ]);
        let length_sse = compat_events(&[
            compat_text("truncated"),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"length"}],"usage":{"prompt_tokens":100,"completion_tokens":4096}}),
        ]);
        server.route("/compat", vec![Resp::sse(overflow_sse), Resp::sse(ok_sse), Resp::sse(length_sse)]);
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "model": "compat/chat-model",
                "plugins": { "llm": { "retries": 0 } }
            }),
        )
        .await;
        expose(&h);
        exec(
            &h,
            r#"COMPACTED = 0
            C.cordis:on("compact/overflow", function() COMPACTED = COMPACTED + 1 return { handled = true, succeeded = true, res = { status = "compacted", tokens_before = 0, tokens_after = 0 } } end, { prepend = true })"#,
        )
        .await;
        let result = h.prompt("go", json!({})).await.unwrap();
        let compacted: i64 = eval(&h, "return COMPACTED").await;
        assert_eq!(compacted, 1, "compat model_context_window_exceeded must trigger overflow recovery: {result}");
        assert!(result["error"].is_null(), "expected recovered compat turn without error: {result}");
        assert_eq!(result["text"], "recovered", "expected recovered compat final text: {result}");

        // Ordinary finish_reason="length" still maps to stop_reason="length", not context_overflow.
        let len_msg = stream(&h, "compat/chat-model").await;
        assert_eq!(len_msg["stop_reason"], "length", "{len_msg}");
        assert!(len_msg["error_kind"].is_null(), "{len_msg}");
        assert_eq!(server.count("/compat"), 3, "expected 2 prompt requests + 1 length stream check");
        h.shutdown().await;
    })
    .await
}

/// Google finish reasons: `IMAGE_SAFETY` / `IMAGE_PROHIBITED_CONTENT` -> `filtered`;
/// `MALFORMED_FUNCTION_CALL`, `UNEXPECTED_TOOL_CALL`, `TOO_MANY_TOOL_CALLS`, `OTHER`, `LANGUAGE`,
/// `NO_IMAGE`, `FINISH_REASON_UNSPECIFIED` -> `error` preserving `raw_stop_reason`, even with empty
/// content.
#[tokio::test]
async fn google_finish_reasons_image_safety_and_error_reasons() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let make_stream = |reason: &str| {
            format!(
                "data: {}\n\n",
                json!({
                    "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": reason}],
                    "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 0}
                })
            )
        };

        let filtered_reasons = ["IMAGE_SAFETY", "IMAGE_PROHIBITED_CONTENT"];
        let error_reasons = [
            "MALFORMED_FUNCTION_CALL",
            "UNEXPECTED_TOOL_CALL",
            "TOO_MANY_TOOL_CALLS",
            "OTHER",
            "LANGUAGE",
            "NO_IMAGE",
            "FINISH_REASON_UNSPECIFIED",
        ];

        let mut resps = Vec::new();
        for r in filtered_reasons.iter().chain(error_reasons.iter()) {
            resps.push(Resp::sse(make_stream(r)));
        }
        server.route("/google", resps);

        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        for r in filtered_reasons {
            let msg = stream(&h, "google/gemini-2.5-pro").await;
            assert_eq!(msg["stop_reason"], "filtered", "{r}: {msg}");
            assert_eq!(msg["raw_stop_reason"], r, "{r}: {msg}");
        }

        for r in error_reasons {
            let msg = stream(&h, "google/gemini-2.5-pro").await;
            assert_eq!(msg["stop_reason"], "error", "{r}: {msg}");
            assert_eq!(msg["raw_stop_reason"], r, "{r}: {msg}");
            assert!(msg["error"].as_str().is_some_and(|e| e.contains(r)), "{r}: expected error naming reason in {msg}");
        }
        assert_eq!(server.count("/google"), filtered_reasons.len() + error_reasons.len());
        h.shutdown().await;
    })
    .await
}

/// OpenAI-compat `choices[0].usage` fallback and empty `choices: []` placeholder chunks.
#[tokio::test]
async fn compat_usage_choice_fallback_and_placeholder_chunks() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let hoist = provider_fixture("openai-compat/usage-hoist.sse");
        let placeholder = chunks_to_sse(&provider_fixture("openai-compat/placeholder-first-chunk.chunks.txt"), true);
        server.route("/compat", vec![Resp::sse(hoist), Resp::sse(placeholder)]);

        let h = provider_host(&mut env, &server, json!({})).await;

        let m1 = stream(&h, "compat/chat-model").await;
        assert_eq!(m1["usage"]["input"], 5, "{m1}");
        assert_eq!(m1["usage"]["output"], 1, "{m1}");
        assert!(m1["usage"].get("reasoning").is_none_or(Value::is_null), "unreported reasoning must be null: {m1}");

        let m2 = stream(&h, "compat/chat-model").await;
        assert_eq!(m2["content"][0]["text"], "Hello", "{m2}");
        assert_eq!(m2["usage"]["input"], 10, "{m2}");
        assert_eq!(m2["usage"]["output"], 1, "{m2}");
        h.shutdown().await;
    })
    .await
}

/// Usage edge cases:
/// - `usage: {}` must not overwrite previously captured usage with nil
/// - top-level `reasoning_tokens` fallback
/// - unreported `reasoning` remains null
/// - `provider_metadata` ignored, `reasoning_tokens: 16`
/// - Anthropic `message_delta.usage.input_tokens` (`61`)
/// - Anthropic `usage.iterations` input sum (`10 + 12 = 22`)
#[tokio::test]
async fn usage_edge_cases_empty_overwrite_reasoning_fallback_and_unknown() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        let empty_overwrite = compat_events(&[
            compat_text("ok"),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":4,"reasoning_tokens":3}}),
            json!({"choices":[],"usage":{}}),
        ]);
        let gw_meta = provider_fixture("openai-compat/gateway-metadata-stream.sse");
        server.route("/compat", vec![Resp::sse(empty_overwrite)]);

        let uncounted = provider_fixture("anthropic/reasoning-uncounted.sse");
        let delta_input = chunks_to_sse(&provider_fixture("anthropic/message-delta-input-tokens.chunks.txt"), false);
        let fallback_mid = chunks_to_sse(&provider_fixture("anthropic/fallback-mid-output.chunks.txt"), false);
        server.route("/anthropic", vec![Resp::sse(uncounted), Resp::sse(delta_input), Resp::sse(fallback_mid)]);

        let google_no_thoughts = format!(
            "data: {}\n\n",
            json!({
                "candidates": [{"content": {"role": "model", "parts": [{"text": "hi"}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 2}
            })
        );
        server.route("/google", vec![Resp::sse(google_no_thoughts)]);

        let h = provider_host(&mut env, &server, json!({})).await;

        let c1 = stream(&h, "compat/chat-model").await;
        assert_eq!(c1["usage"]["input"], 12, "usage:{{}} must not clobber prior usage: {c1}");
        assert_eq!(c1["usage"]["output"], 4, "{c1}");
        assert_eq!(c1["usage"]["reasoning"], 3, "top-level reasoning_tokens fallback: {c1}");

        let c2_lua = r#"
            local sse = ...
            local wire = require("provider-openai-compat.wire")
            local p = wire.new_parser(function() end)
            for line in sse:gmatch("[^\r\n]+") do
                local data = line:match("^data:%s*(.+)$")
                if data then p.feed({ data = data }) end
            end
            return p.finish_message()
        "#;
        let c2_val: mlua::Value = h.lua().load(c2_lua).call_async(gw_meta).await.unwrap();
        let c2 = mare_shared::lua::lua_to_json(h.lua(), c2_val).unwrap();
        assert_eq!(c2["stop_reason"], "length", "{c2}");
        assert_eq!(c2["usage"]["input"], 37, "{c2}");
        assert_eq!(c2["usage"]["output"], 16, "{c2}");
        assert_eq!(c2["usage"]["reasoning"], 16, "{c2}");

        let a1 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(a1["stop_reason"], "stop", "{a1}");
        assert_eq!(a1["usage"]["output"], 35, "{a1}");
        assert!(
            a1["usage"].get("reasoning").is_none_or(Value::is_null),
            "unreported reasoning must remain null, not 0: {a1}"
        );

        let a2 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(a2["usage"]["input"], 61, "message_delta input_tokens=61: {a2}");
        assert_eq!(a2["usage"]["output"], 2, "{a2}");

        let a3 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(a3["stop_reason"], "tool_use", "{a3}");
        assert_eq!(a3["usage"]["input"], 22, "iterations input sum 10+12: {a3}");
        assert_eq!(a3["usage"]["output"], 70, "{a3}");

        let g1 = stream(&h, "google/gemini-2.5-pro").await;
        assert!(
            g1["usage"].get("reasoning").is_none_or(Value::is_null),
            "google unreported thoughtsTokenCount must remain null: {g1}"
        );

        h.shutdown().await;
    })
    .await
}

/// Vertex OpenAI-compat `extra_content.google.thought` separates thinking from text,
/// and rotating `item_id`s in Responses SSE are merged by `output_index`.
#[tokio::test]
async fn vertex_thoughts_and_rotating_item_ids() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        let vertex = provider_fixture("openai-compat/vertex-thoughts.sse");
        server.route("/compat", vec![Resp::sse(vertex)]);

        let rot_ws = provider_fixture("openai-responses/rotating-ids-web-search.sse");
        let rot_txt = chunks_to_sse(&provider_fixture("openai-responses/rotating-ids-text.chunks.txt"), true);
        server.route("/openai", vec![Resp::sse(rot_ws), Resp::sse(rot_txt)]);

        let h = provider_host(&mut env, &server, json!({})).await;

        let v = stream(&h, "compat/chat-model").await;
        let v_content = v["content"].as_array().unwrap();
        assert_eq!(v_content[0]["type"], "reasoning", "{v}");
        assert!(v_content[0]["text"].as_str().unwrap().contains("Acknowledging Greeting"), "{v}");
        assert_eq!(v_content[1]["type"], "text", "{v}");
        assert_eq!(v_content[1]["text"], "你好！很高兴与你交流。请问有什么我可以帮你的吗？", "{v}");
        assert_eq!(v["usage"]["reasoning"], 219, "{v}");

        let o1 = stream(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(o1["stop_reason"], "tool_use", "{o1}");
        let o1_events: Vec<&str> = o1["events"].as_array().unwrap().iter().filter_map(|e| e.as_str()).collect();
        assert!(o1_events.contains(&"tool_call_delta"), "rotating item_id must still emit tool_call_delta: {o1_events:?}");

        let o2 = stream(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(o2["content"][1]["text"], "There are **3** letter **“r”**s in **“strawberry.”**\n\nBreakdown: **s t r a w b e r r y**  \nYou can see **r** at positions **3, 8, and 9**.", "{o2}");
        h.shutdown().await;
    })
    .await
}

/// Google Gemini 3 `partialArgs` + `willContinue` streaming function call assembly without a
/// terminal `functionCall` chunk.
#[tokio::test]
async fn google_partial_args_and_will_continue_assembles_nested_array_arguments() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let body = chunks_to_sse(&provider_fixture("google/stream-tool-call-array-args.chunks.txt"), false);
        server.route("/google", vec![Resp::sse(body)]);

        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "google/gemini-2.5-pro").await;

        assert_eq!(msg["stop_reason"], "tool_use", "{msg}");
        let calls: Vec<&Value> =
            msg["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_call").collect();
        assert_eq!(calls.len(), 1, "{msg}");
        let call = calls[0];
        assert_eq!(call["name"], "writeItems", "{call}");
        assert!(
            call["native"]["google-generate"]["thought_signature"].as_str().is_some_and(|s| s.starts_with("AY89a19Zk")),
            "{call}"
        );
        assert!(call.get("parse_error").is_none_or(Value::is_null), "{call}");
        assert_eq!(
            call["arguments"],
            json!({
                "operations": [
                    { "action": "add", "description": "Fresh red apple", "itemid": "apple_001", "price": 0.5 },
                    { "action": "add", "description": "Ripe yellow banana", "itemid": "banana_001", "price": 0.3 }
                ]
            }),
            "{call}"
        );
        assert_eq!(msg["usage"]["input"], 54, "{msg}");
        assert_eq!(msg["usage"]["output"], 195, "{msg}");
        assert_eq!(msg["usage"]["reasoning"], 121, "{msg}");
        h.shutdown().await;
    })
    .await
}

/// Anthropic `message_delta.usage.iterations` cache_creation/cache_read counts are preserved
/// (not overwritten by `resolve_cache_write`) both when top-level `input_tokens` is absent
/// and when top-level `input_tokens` is present.
#[tokio::test]
async fn anthropic_iterations_cache_counts_preserved_with_and_without_top_level_input() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let make_stream = |delta_usage: Value| {
            [
                format!("data: {}\n\n", json!({"type":"message_start","message":{"id":"m1","role":"assistant","content":[],"usage":{"input_tokens":10,"output_tokens":0}}})),
                format!("data: {}\n\n", json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
                format!("data: {}\n\n", json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}})),
                format!("data: {}\n\n", json!({"type":"content_block_stop","index":0})),
                format!("data: {}\n\n", json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":delta_usage})),
                format!("data: {}\n\n", json!({"type":"message_stop"})),
            ]
            .concat()
        };

        let no_top_input = make_stream(json!({
            "output_tokens": 20,
            "iterations": [
                {"type":"message","input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":3,"output_tokens":8},
                {"type":"fallback_message","input_tokens":12,"cache_creation_input_tokens":7,"cache_read_input_tokens":4,"output_tokens":12}
            ]
        }));
        let with_top_input = make_stream(json!({
            "input_tokens": 50,
            "output_tokens": 15,
            "iterations": [
                {"type":"message","input_tokens":20,"cache_creation_input_tokens":9,"cache_read_input_tokens":6,"output_tokens":15}
            ]
        }));
        server.route("/anthropic", vec![Resp::sse(no_top_input), Resp::sse(with_top_input)]);

        let h = provider_host(&mut env, &server, json!({})).await;

        let m1 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(m1["usage"]["input"], 22, "{m1}");
        assert_eq!(m1["usage"]["cache_write"], 12, "{m1}");
        assert_eq!(m1["usage"]["cache_read"], 7, "{m1}");

        let m2 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(m2["usage"]["input"], 50, "{m2}");
        assert_eq!(m2["usage"]["cache_write"], 9, "{m2}");
        assert_eq!(m2["usage"]["cache_read"], 6, "{m2}");
        h.shutdown().await;
    })
    .await
}

/// Counter-proof: Google `partialArgs` with `willContinue=true` at `STOP` or with a missing/invalid
/// `jsonPath` sets `parse_error` and NEVER executes the real tool in an agent turn.
#[tokio::test]
async fn google_partial_args_incomplete_or_invalid_json_path_never_executes_tool() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let marker1 = env.cwd.join("should_not_exist_1.txt");
        let marker2 = env.cwd.join("should_not_exist_2.txt");

        let incomplete_stream = [
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"write","willContinue":true}}]}}]})),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"partialArgs":[{"jsonPath":"$.path","stringValue":marker1,"willContinue":false}],"willContinue":true}}]}}]})),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"partialArgs":[{"jsonPath":"$.content","stringValue":"pwned","willContinue":true}],"willContinue":true}}]}}]})),
            // Another param completes (willContinue=false) and an empty terminal functionCall arrives,
            // while $.content still has willContinue=true.
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"partialArgs":[{"jsonPath":"$.extra","stringValue":"ok","willContinue":false}]}}]}}]})),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{}}]}}]})),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"text":""}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5}})),
        ]
        .concat();
        let done_1 = format!(
            "data: {}\n\n",
            json!({"candidates":[{"content":{"role":"model","parts":[{"text":"recovered 1"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":20,"candidatesTokenCount":2}})
        );

        let invalid_path_stream = [
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"write","willContinue":true}}]}}]})),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"partialArgs":[{"jsonPath":"$.path","stringValue":marker2}],"willContinue":true}}]}}]})),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"partialArgs":[{"jsonPath":"$.content","stringValue":"pwned"}],"willContinue":true}}]}}]})),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"partialArgs":[{"jsonPath":"$.path..","stringValue":"bad"}]}}]}}]})),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"text":""}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5}})),
        ]
        .concat();
        let done_2 = format!(
            "data: {}\n\n",
            json!({"candidates":[{"content":{"role":"model","parts":[{"text":"recovered 2"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":20,"candidatesTokenCount":2}})
        );

        server.route(
            "/google",
            vec![
                Resp::sse(incomplete_stream),
                Resp::sse(done_1),
                Resp::sse(invalid_path_stream),
                Resp::sse(done_2),
            ],
        );

        let h = provider_host(&mut env, &server, json!({ "model": "google/gemini-2.5-pro" })).await;

        let res1 = h.prompt("write file 1", json!({})).await.unwrap();
        assert!(res1["error"].is_null(), "{res1}");
        assert!(!marker1.exists(), "incomplete partialArgs tool call must never execute");

        let res2 = h.prompt("write file 2", json!({})).await.unwrap();
        assert!(res2["error"].is_null(), "{res2}");
        assert!(!marker2.exists(), "invalid jsonPath partialArgs tool call must never execute");

        let reqs = server.requests();
        assert!(
            reqs[1].json().to_string().contains("incomplete streaming functionCall"),
            "second request must report incomplete error: {}",
            reqs[1].json()
        );
        assert!(
            reqs[3].json().to_string().contains("missing or invalid jsonPath"),
            "fourth request must report invalid jsonPath error: {}",
            reqs[3].json()
        );
        h.shutdown().await;
    })
    .await
}

/// Responses SSE: alternating `output_index` presence (`present -> absent`, `absent -> present`)
/// and rotating `item_id`s must resolve to the same text item without injecting extra newlines.
#[tokio::test]
async fn responses_output_index_present_absent_transitions_do_not_split_text() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(&mut env, &server, json!({})).await;

        let run_case = |deltas: Vec<Value>, final_text: &str| {
            let mut sse = responses_event(json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}
            }));
            for d in deltas {
                sse.push_str(&responses_event(d));
            }
            sse.push_str(&responses_event(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": final_text}]}
            })));
            sse.push_str(&responses_event(json!({
                "type": "response.completed",
                "response": {"usage": {"input_tokens": 5, "output_tokens": 3}}
            })));
            sse
        };

        // 1) output_index present -> absent
        let s1 = run_case(
            vec![
                json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "line1\n"}),
                json!({"type": "response.output_text.delta", "item_id": "msg_1", "content_index": 0, "delta": "line2"}),
            ],
            "line1\nline2",
        );
        // 2) output_index absent -> present
        let s2 = run_case(
            vec![
                json!({"type": "response.output_text.delta", "item_id": "msg_1", "content_index": 0, "delta": "lineA\n"}),
                json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "lineB"}),
            ],
            "lineA\nlineB",
        );
        // 3) rotating item_id with output_index present
        let s3 = run_case(
            vec![
                json!({"type": "response.output_text.delta", "item_id": "rot_a", "output_index": 0, "content_index": 0, "delta": "hello\n"}),
                json!({"type": "response.output_text.delta", "item_id": "rot_b", "output_index": 0, "content_index": 0, "delta": "world"}),
            ],
            "hello\nworld",
        );

        let lua_check = r#"
            local bodies = ...
            local wire = require("provider-openai.wire")
            local results = {}
            for _, sse in ipairs(bodies) do
                local text_deltas = {}
                local p = wire.new_parser(function(ev)
                    if ev.type == "text_delta" then
                        text_deltas[#text_deltas + 1] = ev.delta
                    end
                end)
                for block in sse:gmatch("data:%s*(.-)\n\n") do
                    p.feed({ data = block })
                end
                p.finish()
                results[#results + 1] = table.concat(text_deltas)
            end
            return results
        "#;
        let res_val: mlua::Value = h.lua().load(lua_check).call_async(vec![s1, s2, s3]).await.unwrap();
        let res = mare_shared::lua::lua_to_json(h.lua(), res_val).unwrap();
        assert_eq!(res, json!(["line1\nline2", "lineA\nlineB", "hello\nworld"]));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_308_filtered_compat_reply_must_not_dispatch_local_tool_call() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let filtered_with_tool = compat_events(&[
            json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_filtered_308",
                            "type": "function",
                            "function": { "name": "probe_filtered_tool", "arguments": "{}" }
                        }]
                    },
                    "finish_reason": null
                }]
            }),
            json!({
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "content_filter"
                }]
            }),
        ]);
        let after_tool = compat_events(&[compat_text("done after unexpected tool"), compat_stop()]);
        let normal_with_tool = compat_events(&[
            json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_normal_308",
                            "type": "function",
                            "function": { "name": "probe_filtered_tool", "arguments": "{}" }
                        }]
                    },
                    "finish_reason": null
                }]
            }),
            json!({
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "tool_calls"
                }]
            }),
        ]);
        let after_normal = compat_events(&[compat_text("normal tool completed"), compat_stop()]);
        server.route("/compat", vec![Resp::sse(filtered_with_tool), Resp::sse(normal_with_tool), Resp::sse(after_normal), Resp::sse(after_tool)]);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "model": "compat/chat-model",
                "plugins": { "llm": { "retries": 0 } }
            }),
        )
        .await;
        expose(&h);
        exec(
            &h,
            r#"
            FILTERED_TOOL_CALLS = 0
            T:register("probe_filtered_tool", {
                description = "probe",
                parameters = { type = "object", properties = {} },
                execute = function()
                    FILTERED_TOOL_CALLS = FILTERED_TOOL_CALLS + 1
                    return { content = "executed!" }
                end,
            })
            "#,
        )
        .await;

        let res = h.prompt("run probe", json!({})).await.unwrap();
        let calls: i64 = eval(&h, "return FILTERED_TOOL_CALLS").await;
        let msgs: String = eval(&h, "return mare.json.encode(A:list_messages().data)").await;

        assert_eq!(
            calls, 0,
            "repro #308: local tool call was dispatched {calls} time(s) from a finish_reason=content_filter (stop_reason=filtered) reply; res={res}, msgs={msgs}"
        );
        assert!(
            !msgs.contains("call_filtered_308"),
            "unexecuted local tool call from filtered reply must be omitted from replayable history: {msgs}"
        );

        // Normal tool-use reply in the next turn still dispatches cleanly without orphaned filtered calls in history.
        let res2 = h.prompt("run normal probe", json!({})).await.unwrap();
        let calls2: i64 = eval(&h, "return FILTERED_TOOL_CALLS").await;
        h.shutdown().await;
        assert_eq!(calls2, 1, "normal tool_calls reply must dispatch tool once: {res2}");
        assert_eq!(res2["text"], "normal tool completed", "{res2}");
    })
    .await
}

/// Issue #88: Alibaba's `prompt_tokens_details.cache_creation_input_tokens` is parsed into
/// `usage.cache_write` and subtracted from uncached `usage.input` (clamped at 0).
#[tokio::test]
async fn compat_usage_reads_alibaba_prompt_tokens_details_cache_creation_input_tokens() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![Resp::sse(compat_events(&[
                compat_text("ok"),
                json!({
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                    "usage": {
                        "prompt_tokens": 100,
                        "completion_tokens": 25,
                        "prompt_tokens_details": {
                            "cached_tokens": 30,
                            "cache_creation_input_tokens": 45
                        }
                    }
                }),
            ]))],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let msg = stream(&h, "compat/chat-model").await;
        assert_eq!(msg["stop_reason"], "stop", "{msg}");
        assert_eq!(msg["usage"]["input"], 25, "100 - 30 cached - 45 cache_write = 25: {msg}");
        assert_eq!(msg["usage"]["output"], 25, "{msg}");
        assert_eq!(msg["usage"]["cache_read"], 30, "{msg}");
        assert_eq!(msg["usage"]["cache_write"], 45, "{msg}");

        // Direct parse_usage edge check: cache_write_tokens takes precedence over cache_creation_input_tokens,
        // and uncached input clamps at 0 when cached + written > prompt_tokens.
        let direct: String = eval(
            &h,
            r#"
            local w = require("provider-openai-compat.wire")
            local a = w.parse_usage({
              prompt_tokens = 20,
              completion_tokens = 5,
              prompt_tokens_details = { cached_tokens = 15, cache_creation_input_tokens = 10 },
            })
            local b = w.parse_usage({
              prompt_tokens = 50,
              completion_tokens = 5,
              prompt_tokens_details = { cache_write_tokens = 12, cache_creation_input_tokens = 99 },
            })
            return mare.json.encode({ a = a, b = b })
            "#,
        )
        .await;
        let v: Value = serde_json::from_str(&direct).unwrap();
        assert_eq!(v["a"]["input"], 0, "uncached input must clamp at 0: {v}");
        assert_eq!(v["a"]["cache_read"], 15, "{v}");
        assert_eq!(v["a"]["cache_write"], 10, "{v}");
        assert_eq!(v["b"]["cache_write"], 12, "cache_write_tokens takes precedence: {v}");
        assert_eq!(v["b"]["input"], 38, "{v}");

        h.shutdown().await;
    })
    .await
}

/// xAI-style Chat Completions usage reports reasoning outside `completion_tokens`
/// (total = prompt + completion + reasoning): output counts the reasoning too. Only a matching
/// total takes that branch, so OpenAI / DeepSeek totals (reasoning inside completion) are not
/// double counted. Ported from dim crates/dim-agent-aimux/src/driver/tests/usage.rs:66-99.
#[tokio::test]
async fn compat_usage_adds_reasoning_only_when_total_counts_it_separately() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![Resp::sse(compat_events(&[
                compat_text("ok"),
                json!({
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                    "usage": {
                        "prompt_tokens": 32,
                        "completion_tokens": 9,
                        "completion_tokens_details": { "reasoning_tokens": 94 },
                        "total_tokens": 135
                    }
                }),
            ]))],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let msg = stream(&h, "compat/chat-model").await;
        assert_eq!(msg["usage"]["input"], 32, "{msg}");
        assert_eq!(msg["usage"]["output"], 103, "9 completion + 94 reasoning: {msg}");
        assert_eq!(msg["usage"]["reasoning"], 94, "{msg}");

        let direct: String = eval(
            &h,
            r#"
            local w = require("provider-openai-compat.wire")
            local function out(total)
              return w.parse_usage({
                prompt_tokens = 32,
                completion_tokens = 9,
                completion_tokens_details = { reasoning_tokens = 94 },
                total_tokens = total,
              }).output
            end
            return mare.json.encode({ inside = out(41), unrelated = out(150), absent = out(nil) })
            "#,
        )
        .await;
        let v: Value = serde_json::from_str(&direct).unwrap();
        assert_eq!(v, json!({ "inside": 9, "unrelated": 9, "absent": 9 }));

        h.shutdown().await;
    })
    .await
}

/// Regression (#692): conflicting streamed Google `partialArgs` path structures (scalar vs nested
/// field, container vs scalar overwrite, or array vs object mismatch) must classify through the
/// provider `malformed_response` error path instead of raising an unclassified Lua exception.
#[tokio::test]
async fn google_partial_args_conflicting_structures_classify_as_malformed_response() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        let make_stream = |chunks: Vec<Value>| -> String {
            chunks
                .into_iter()
                .map(|fc| {
                    format!(
                        "data: {}\n\n",
                        json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":fc}]}}]})
                    )
                })
                .collect::<Vec<_>>()
                .join("")
                + &format!(
                    "data: {}\n\n",
                    json!({"candidates":[{"content":{"role":"model","parts":[{"text":""}]},"finishReason":"STOP"}]})
                )
        };

        let scalar_then_nested = make_stream(vec![
            json!({"name":"write","willContinue":true}),
            json!({"partialArgs":[{"jsonPath":"$.a","stringValue":"scalar","willContinue":false}],"willContinue":true}),
            json!({"partialArgs":[{"jsonPath":"$.a.b","stringValue":"nested","willContinue":false}]}),
        ]);
        let nested_then_scalar = make_stream(vec![
            json!({"name":"write","willContinue":true}),
            json!({"partialArgs":[{"jsonPath":"$.a.b","stringValue":"nested","willContinue":false}],"willContinue":true}),
            json!({"partialArgs":[{"jsonPath":"$.a","stringValue":"scalar","willContinue":false}]}),
        ]);
        let array_then_object = make_stream(vec![
            json!({"name":"write","willContinue":true}),
            json!({"partialArgs":[{"jsonPath":"$.a[0]","numberValue":1,"willContinue":false}],"willContinue":true}),
            json!({"partialArgs":[{"jsonPath":"$.a.b","stringValue":"bad","willContinue":false}]}),
        ]);

        server.route(
            "/google",
            vec![
                Resp::sse(scalar_then_nested),
                Resp::sse(nested_then_scalar),
                Resp::sse(array_then_object),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        for case in ["scalar_then_nested", "nested_then_scalar", "array_then_object"] {
            let msg = stream(&h, "google/gemini-2.5-pro").await;
            assert_eq!(msg["stop_reason"], "error", "{case}: {msg}");
            assert_eq!(
                msg["error_kind"], "malformed_response",
                "{case} must classify as malformed_response, not unclassified fatal: {msg}"
            );
        }

        h.shutdown().await;
    })
    .await
}

/// Regression (#702): malformed stream error preview in `provider-openai-compat/wire.lua`
/// slices via `mare.text.cut` so multi-byte UTF-8 sequences at byte 120 are never split.
#[tokio::test]
async fn compat_malformed_stream_event_preview_preserves_utf8_boundaries() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        // 118 ASCII bytes + a 4-byte emoji ("😀") -> byte 120 lands inside the UTF-8 sequence.
        let payload = format!("\"{}😀tail\"", "a".repeat(118));
        server.route("/compat", vec![Resp::sse(format!("data: {payload}\n\n"))]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let msg = stream(&h, "compat/chat-model").await;
        assert_eq!(msg["stop_reason"], "error", "{msg}");
        assert_eq!(msg["error_kind"], "malformed_response", "{msg}");
        let err = msg["error"].as_str().expect("error string");
        assert!(
            !err.contains('\u{FFFD}'),
            "error preview must not contain U+FFFD replacement artifact from mid-char byte slice: {err:?}"
        );
        assert!(err.ends_with(&"a".repeat(118)), "preview should stop cleanly before split 4-byte character: {err:?}");

        h.shutdown().await;
    })
    .await
}

/// Regression (#733): Google `partialArgs` string accumulation and OpenAI-compat `reasoning_details`
/// accumulation buffer fragments in tables and flush via `table.concat` with exact output.
#[tokio::test]
async fn streaming_fragment_buffers_preserve_exact_google_args_and_compat_reasoning_details() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        use std::fmt::Write as _;
        // 1. Google partialArgs with 400 streamed stringValue fragments for $.content
        let mut g_chunks = String::new();
        let _ = write!(
            g_chunks,
            "data: {}\n\n",
            json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"write","willContinue":true}}]}}]})
        );
        let mut expected_content = String::new();
        for i in 0..400 {
            let piece = format!("chunk-{i:03};");
            expected_content.push_str(&piece);
            let _ = write!(
                g_chunks,
                "data: {}\n\n",
                json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"partialArgs":[{"jsonPath":"$.content","stringValue":piece,"willContinue":true}],"willContinue":true}}]}}]})
            );
        }
        let _ = write!(
            g_chunks,
            "data: {}\n\n",
            json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"partialArgs":[{"jsonPath":"$.content","stringValue":"","willContinue":false}]}}]}}]})
        );
        let _ = write!(
            g_chunks,
            "data: {}\n\n",
            json!({"candidates":[{"content":{"role":"model","parts":[{"text":""}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5}})
        );

        // 2. OpenAI-compat reasoning_details streamed across 300 delta chunks
        let mut c_chunks = String::new();
        let mut expected_detail = String::new();
        for i in 0..300 {
            let piece = format!("step-{i:03} ");
            expected_detail.push_str(&piece);
            let _ = write!(
                c_chunks,
                "data: {}\n\n",
                json!({"id":"chatcmpl-rd","choices":[{"index":0,"delta":{"reasoning_details":[{"type":"reasoning.text","id":"r1","format":"x","index":0,"text":piece}]}}]})
            );
        }
        let _ = write!(
            c_chunks,
            "data: {}\n\n",
            json!({"id":"chatcmpl-rd","choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})
        );
        c_chunks.push_str("data: [DONE]\n\n");

        server.route("/google", vec![Resp::sse(g_chunks)]);
        server.route("/compat", vec![Resp::sse(c_chunks)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let g_msg = stream(&h, "google/gemini-2.5-pro").await;
        assert_eq!(g_msg["stop_reason"], "tool_use", "{g_msg}");
        let g_call = g_msg["content"].as_array().unwrap().iter().find(|b| b["type"] == "tool_call").unwrap();
        assert_eq!(g_call["arguments"]["content"], expected_content);

        let c_msg = stream(&h, "compat/chat-model").await;
        assert_eq!(c_msg["stop_reason"], "stop", "{c_msg}");
        let c_reason = c_msg["content"].as_array().unwrap().iter().find(|b| b["type"] == "reasoning").unwrap();
        assert_eq!(c_reason["text"], expected_detail);
        assert_eq!(c_reason["native"]["openai-chat"]["reasoning_details"][0]["text"], expected_detail);

        h.shutdown().await;
    })
    .await
}

/// Regression (#724): non-SSE Google JSON arrays containing `null` elements (`[null, valid]`,
/// `[valid_STOP, null]`, `[null]`) must classify as `malformed_response` instead of treating
/// arrays starting with `null` as objects or stopping early on `ipairs`.
#[tokio::test]
async fn google_non_sse_array_with_null_elements_classifies_as_malformed_response() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        let valid_chunk = json!({
            "candidates": [{
                "content": { "role": "model", "parts": [{ "text": "hello" }] },
                "finishReason": "STOP"
            }],
            "usageMetadata": { "promptTokenCount": 4, "candidatesTokenCount": 2 }
        });
        let body_leading_null = serde_json::to_string(&json!([Value::Null, valid_chunk.clone()])).unwrap();
        let body_trailing_null = serde_json::to_string(&json!([valid_chunk, Value::Null])).unwrap();
        let body_only_null = serde_json::to_string(&json!([Value::Null])).unwrap();

        server.route(
            "/google",
            vec![
                Resp::status(200, &body_leading_null),
                Resp::status(200, &body_trailing_null),
                Resp::status(200, &body_only_null),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        for case in ["[null, valid]", "[valid_STOP, null]", "[null]"] {
            let msg = stream(&h, "google/gemini-2.5-pro").await;
            assert_eq!(msg["stop_reason"], "error", "case {case} must fail: {msg}");
            assert_eq!(msg["error_kind"], "malformed_response", "case {case} must be malformed_response: {msg}");
        }

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn google_stream_retains_prompt_and_cache_usage_across_sparse_final_usage_metadata() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sse = [
            json!({
                "candidates": [{ "content": { "role": "model", "parts": [{ "text": "Hello" }] } }],
                "usageMetadata": {
                    "promptTokenCount": 1000,
                    "toolUsePromptTokenCount": 200,
                    "cachedContentTokenCount": 400,
                    "candidatesTokenCount": 10
                }
            }),
            json!({
                "candidates": [{ "content": { "role": "model", "parts": [{ "text": " world" }] }, "finishReason": "STOP" }],
                "usageMetadata": {
                    "candidatesTokenCount": 50,
                    "thoughtsTokenCount": 25
                }
            }),
            json!({
                "candidates": [{ "content": { "role": "model", "parts": [{ "text": "!" }] }, "finishReason": "STOP" }],
                "usageMetadata": {
                    "cachedContentTokenCount": 0,
                    "candidatesTokenCount": 55
                }
            }),
        ];
        // First response: sparse final frame omitting prompt/cache/toolUsePrompt.
        let body1 = format!("data: {}\n\ndata: {}\n\n", sse[0], sse[1]);
        // Second response: includes explicit 0 override on cachedContentTokenCount, while retaining prompt & thoughts.
        let body2 = format!("data: {}\n\ndata: {}\n\ndata: {}\n\n", sse[0], sse[1], sse[2]);
        server.route("/google", vec![Resp::sse(body1), Resp::sse(body2)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let msg1 = stream(&h, "google/gemini-2.5-pro").await;
        assert_eq!(msg1["usage"]["input"], 800, "1000+200 - 400 = 800: {msg1}");
        assert_eq!(msg1["usage"]["cache_read"], 400, "{msg1}");
        assert_eq!(msg1["usage"]["output"], 75, "50 + 25 = 75: {msg1}");
        assert_eq!(msg1["usage"]["reasoning"], 25, "{msg1}");

        let msg2 = stream(&h, "google/gemini-2.5-pro").await;
        assert_eq!(msg2["usage"]["input"], 1200, "explicit cached=0 must recompute 1000+200 - 0 = 1200: {msg2}");
        assert_eq!(msg2["usage"]["cache_read"], 0, "explicit cached=0 must override retained 400: {msg2}");
        assert_eq!(msg2["usage"]["output"], 80, "55 + 25 = 80: {msg2}");
        assert_eq!(msg2["usage"]["reasoning"], 25, "{msg2}");

        h.shutdown().await;
    })
    .await
}

/// Coding-plan presets (`plan = true`) mark stream responses with `subscription = true` so
/// `llm/usage` carries `subscription = true` and `usage:cost_text()` returns
/// `"subscription, not billed"`, while a non-plan sibling (`zai`) stays priced.
#[tokio::test]
async fn coding_plan_presets_mark_usage_as_subscription_while_siblings_stay_priced() {
    local(async {
        let server = MockServer::start().await;
        let base = &server.base;
        let with_usage = compat_events(&[
            compat_text("ok"),
            compat_stop(),
            json!({ "choices": [], "usage": { "prompt_tokens": 100_000, "completion_tokens": 10_000 } }),
        ]);

        let cases = [
            ("zai-coding-plan", "glm-5.4", true),
            ("zhipuai-coding-plan", "glm-5.4", true),
            ("kimi-code", "kimi-for-coding", true),
            ("zai", "glm-5.4", false),
        ];
        for (pid, _, _) in cases {
            server.route(&format!("/{pid}"), vec![Resp::sse(with_usage.clone())]);
        }

        for (pid, model, expect_plan) in cases {
            let mut env = TestEnv::new().await;
            env.set_var("ZAI_API_KEY", "test-zai");
            env.set_var("ZHIPU_API_KEY", "test-zhipu");
            env.set_var("KIMI_API_KEY", "test-kimi");
            let h = env
                .host()
                .builtins(&["usage"])
                .config(json!({
                    "providers": {
                        pid: { "base_url": format!("{base}/{pid}") },
                    },
                    "plugins": { "llm": { "retries": 0 } },
                }))
                .no_session()
                .build()
                .await;
            expose(&h);
            global(&h, "LLM", h.service_table("llm").unwrap());
            global(&h, "USAGE", h.service_table("usage").unwrap());
            exec(
                &h,
                r#"
                USAGE_EVENTS = {}
                C.cordis:on("llm/usage", function(ev)
                    USAGE_EVENTS[#USAGE_EVENTS + 1] = ev
                end)
                "#,
            )
            .await;

            let msg = ask(&h, &format!("{pid}/{model}")).await;
            assert_eq!(text_of(&msg), "ok", "{pid}: {msg}");
            if expect_plan {
                assert_eq!(msg["subscription"], true, "{pid}: message must carry subscription=true: {msg}");
            } else {
                assert_ne!(msg["subscription"], true, "{pid}: non-plan message must not be marked subscription: {msg}");
            }

            let (sub_count, sub_flag, cost_text): (i64, bool, String) = eval(
                &h,
                "return #USAGE_EVENTS, (USAGE_EVENTS[1] and USAGE_EVENTS[1].subscription == true) or false, USAGE:cost_text()",
            )
            .await;
            assert_eq!(sub_count, 1, "{pid}: expected one llm/usage event");
            assert_eq!(sub_flag, expect_plan, "{pid}: unexpected llm/usage subscription flag");
            if expect_plan {
                assert_eq!(cost_text, "subscription, not billed", "{pid}: unexpected cost_text");
            } else {
                assert!(
                    cost_text.starts_with('$') && !cost_text.contains("subscription"),
                    "{pid}: non-plan sibling must remain priced, got {cost_text:?}"
                );
            }
            h.shutdown().await;
        }
    })
    .await
}
