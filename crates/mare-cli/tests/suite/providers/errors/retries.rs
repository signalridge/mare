use super::*;

/// PROV-E1 / others #15: HTTP errors extract and surface server request-id / trace-id headers
/// (Kimi `errors.test.ts:200-297`, `openai-quota-error.ts`).
#[tokio::test]
async fn http_errors_preserve_server_request_id() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                Resp::status(400, r#"{"error":{"message":"bad param"}}"#).header("x-request-id", "req-abc-123"),
                Resp::status(400, r#"{"error":{"message":"bad param"}}"#).header("x-trace-id", "trace-xyz-789"),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;

        let m1 = stream(&h, "deepseek/deepseek-chat").await;
        assert!(m1["error"].as_str().unwrap().contains("req-abc-123"), "x-request-id must appear in error: {m1}");

        let m2 = stream(&h, "deepseek/deepseek-chat").await;
        assert!(m2["error"].as_str().unwrap().contains("trace-xyz-789"), "x-trace-id must appear in error: {m2}");

        let rid: Option<String> = eval(
            &h,
            r#"local e = LLM:http_error("Anthropic", { status = 400, headers = { ["request-id"] = "req-anth-42" }, text = function() return '{"error":{"message":"bad"}}' end })
               return e.request_id"#,
        ).await;
        assert_eq!(rid.as_deref(), Some("req-anth-42"));
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 review #1: Minute rate limit 429 ("Token usage per minute exceeds the limit of 10000")
/// must retry as rate_limit and succeed WITHOUT triggering agent compaction.
#[tokio::test]
async fn minute_rate_limit_429_retries_without_compaction() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route(
            "/compat",
            vec![
                Resp::status(429, r#"{"error":{"message":"Token usage per minute exceeds the limit of 10000"}}"#)
                    .header("retry-after", "0"),
                Resp::sse(ok_sse),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "model": "deepseek/deepseek-chat",
                "providers": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
            }),
        )
        .await;
        expose(&h);
        exec(
            &h,
            r#"COMPACTED = 0
            K = C.cordis:get("compact")
            K.run = function(_, opts) COMPACTED = COMPACTED + 1 return true end"#,
        )
        .await;

        let result = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(
            eval::<i64>(&h, "return COMPACTED").await,
            0,
            "429 minute rate limit must not trigger compaction: {result}"
        );
        assert_eq!(server.count("/compat"), 2, "429 minute rate limit must retry and succeed: {result}");
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 review #4: OpenAI Responses route (HTTP and in-stream error paths) wires
/// parse_reply_left and retries with max_output_tokens = remaining room.
#[tokio::test]
async fn responses_route_retries_with_remaining_reply_room() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let err_msg = "This model's maximum context length is 100000 tokens. However, you requested 120000 tokens (80000 in the messages, 40000 in the completion).";
        let stream_err = format!(
            "event: response.failed\ndata: {}\n\n",
            json!({
                "type": "response.failed",
                "response": { "error": { "message": err_msg, "code": "context_length_exceeded" } }
            })
        );
        server.route(
            "/openai",
            vec![
                Resp::status(400, json!({"error": {"message": err_msg, "code": "invalid_request_error"}}).to_string()),
                Resp::sse(fixture("openai-responses.sse")),
                Resp::sse(stream_err),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;

        let m_http = stream(&h, "openai/gpt-6.1-terra").await;
        assert_ne!(m_http["stop_reason"], "error", "Responses HTTP 400 with reply_left must retry: {m_http}");
        let reqs = server.requests();
        let body2: Value = serde_json::from_str(&reqs[1].body).unwrap();
        assert_eq!(body2["max_output_tokens"], 20000, "second Responses request must set max_output_tokens = 20000");

        let m_stream = stream(&h, "openai/gpt-6.1-terra").await;
        assert_ne!(m_stream["stop_reason"], "error", "Responses in-stream error with reply_left must retry: {m_stream}");
        let reqs = server.requests();
        let body4: Value = serde_json::from_str(&reqs[3].body).unwrap();
        assert_eq!(body4["max_output_tokens"], 20000, "fourth Responses request must set max_output_tokens = 20000");
        assert_eq!(server.count("/openai"), 4);
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 review #6: Budget-adjusted reply_left retry must run on_attempt (stopping on
/// persistence failure) and emit llm/retry with reset = true when partial output was streamed.
#[tokio::test]
async fn budget_adjusted_retry_runs_on_attempt_and_emits_retry_reset() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let err_msg = "This model's maximum context length is 100000 tokens. However, you requested 120000 tokens (80000 in the messages, 40000 in the completion).";
        let partial_then_err = format!(
            "data: {}\n\ndata: {}\n\n",
            json!({"choices":[{"index":0,"delta":{"content":"partial "}}]}),
            json!({"error":{"message": err_msg, "code": "invalid_request_error"}})
        );
        server.route(
            "/compat",
            vec![
                // Case 1: on_attempt fails -> no second call
                Resp::status(400, json!({"error": {"message": err_msg}}).to_string()),
                // Case 2: partial output then error -> on_attempt succeeds, llm/retry emitted with reset=true
                Resp::sse(partial_then_err),
                Resp::sse(fixture("openai-compat.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        expose(&h);

        // Case 1: on_attempt returns false -> must fail with kind="persist" and NOT make a 2nd request
        let m_persist: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            h.lua()
                .load(
                    r#"local m = LLM:resolve("deepseek/deepseek-reasoner")
                    ON_ATTEMPT_CALLS = 0
                    return LLM:stream({
                        model = m,
                        messages = {{ role = "user", content = {{ { type = "text", text = "hi" } }} }},
                        on_attempt = function() ON_ATTEMPT_CALLS = ON_ATTEMPT_CALLS + 1 return false end,
                    })"#,
                )
                .call_async::<mlua::Value>(())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(m_persist["error_kind"], "persist", "on_attempt failure must surface as persist: {m_persist}");
        assert_eq!(eval::<i64>(&h, "return ON_ATTEMPT_CALLS").await, 1);
        assert_eq!(server.count("/compat"), 1, "on_attempt failure must prevent second provider call");

        // Case 2: partial output before error -> llm/retry emitted with reset = true
        let m_reset: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            h.lua()
                .load(
                    r#"local m = LLM:resolve("deepseek/deepseek-reasoner")
                    RETRY_EVENTS = {}
                    ON_ATTEMPT_CALLS = 0
                    C.cordis:on("llm/retry", function(ev) table.insert(RETRY_EVENTS, ev) end)
                    return LLM:stream({
                        model = m,
                        messages = {{ role = "user", content = {{ { type = "text", text = "hi" } }} }},
                        on_attempt = function() ON_ATTEMPT_CALLS = ON_ATTEMPT_CALLS + 1 return true end,
                    })"#,
                )
                .call_async::<mlua::Value>(())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_ne!(m_reset["stop_reason"], "error", "partial+error with reply_left must retry and succeed: {m_reset}");
        assert_eq!(eval::<i64>(&h, "return ON_ATTEMPT_CALLS").await, 1);
        assert_eq!(eval::<i64>(&h, "return #RETRY_EVENTS").await, 1);
        assert!(eval::<bool>(&h, "return RETRY_EVENTS[1].reset == true").await);
        assert_eq!(server.count("/compat"), 3);
        h.shutdown().await;
    })
    .await
}

/// b47 review #1: reply_left retry must respect the `retries` budget (retries = 0 sends no 2nd request).
#[tokio::test]
async fn reply_left_retry_respects_retries_zero() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let err_msg = "This model's maximum context length is 100000 tokens. However, you requested 120000 tokens (80000 in the messages, 40000 in the completion).";
        server.route(
            "/openai",
            vec![
                Resp::status(400, json!({"error": {"message": err_msg, "code": "invalid_request_error"}}).to_string()),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;
        let m = stream(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(m["stop_reason"], "error", "retries = 0 must not retry on reply_left: {m}");
        assert_eq!(m["error_kind"], "context_overflow", "must fall through to context_overflow: {m}");
        assert_eq!(server.count("/openai"), 1, "retries = 0 must make exactly 1 request");
        h.shutdown().await;
    })
    .await
}

/// b47 review #2: Responses route with drop_fields containing max_output_tokens skips reply_left retry.
#[tokio::test]
async fn responses_drop_fields_skips_reply_left_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENCODE_API_KEY", "test-opencode");
        let server = MockServer::start().await;
        let err_msg = "This model's maximum context length is 100000 tokens. However, you requested 120000 tokens (80000 in the messages, 40000 in the completion).";
        server.route(
            "/openai",
            vec![
                Resp::status(400, json!({"error": {"message": err_msg, "code": "invalid_request_error"}}).to_string()),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "provider-opencode-go": {
                        "base_url": format!("{}/openai", server.base),
                        "routes": {
                            "responses": {
                                "drop_fields": ["max_output_tokens"]
                            }
                        }
                    }
                }
            }),
        )
        .await;
        let m = stream(&h, "opencode-go/glm-5.3-flash").await;
        assert_eq!(m["stop_reason"], "error", "drop_fields=max_output_tokens must not retry on reply_left: {m}");
        assert_eq!(m["error_kind"], "context_overflow", "must fall through to context_overflow: {m}");
        assert_eq!(server.count("/openai"), 1, "must make exactly 1 request when max_output_tokens is dropped");
        h.shutdown().await;
    })
    .await
}

/// Anthropic `stop_reason: "sensitive"` with empty content must map to `stop_reason: "filtered"`
/// (never retried as a server error) and preserve `raw_stop_reason: "sensitive"`.
#[tokio::test]
async fn anthropic_sensitive_stop_reason_is_non_retryable_filtered_and_preserves_raw() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sensitive_sse = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sensitive\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"sensitive\"},\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";
        server.route("/anthropic", vec![Resp::sse(sensitive_sse), Resp::sse(sensitive_sse)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 2 } } })).await;

        let m = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(m["stop_reason"], "filtered", "{m}");
        assert_eq!(m["raw_stop_reason"], "sensitive", "{m}");
        assert!(m["error"].as_str().is_some_and(|e| e.contains("sensitive")), "{m}");
        assert_eq!(server.count("/anthropic"), 1, "sensitive stop_reason must not be retried: {m}");

        h.shutdown().await;
    })
    .await
}

/// Real session persistence + index scan for an Anthropic `stop_reason: "sensitive"` empty-content
/// refusal (Lua encodes `{}` as `"content":{}`): must neither fail `session.invalid_record` nor
/// drop the message/tokens from `index::scan`.
#[tokio::test]
async fn anthropic_sensitive_refusal_persists_and_scans_in_session() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sensitive_sse = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sensitive\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"sensitive\"},\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";
        server.route("/anthropic", vec![Resp::sse(sensitive_sse)]);
        env.set_var("ANTHROPIC_API_KEY", "test-anthropic");
        let h = env
            .host()
            .config(json!({
                "model": "anthropic/claude-sonnet-5-5",
                "plugins": {
                    "provider-anthropic": { "base_url": format!("{}/anthropic", server.base) },
                    "llm": { "retry_base_ms": 1 },
                },
            }))
            .build()
            .await;

        let res = h.prompt("hello", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(res["messages"][1]["stop_reason"], "filtered", "{res}");
        expose(&h);
        let (path, persist_err, indexed): (String, Option<String>, String) = eval(
            &h,
            r#"
            local rows = mare.store.index_read({ scope = 'all', kind = 'any', archived = 'any' })
            return S:info().path, A:persist_error(), mare.json.encode(rows)
            "#,
        )
        .await;
        assert!(persist_err.is_none(), "empty content refusal must not fail persistence: {persist_err:?}");
        let entries = mare_store::read_entries(std::path::Path::new(&path)).unwrap();
        let assistant = entries
            .iter()
            .find(|e| e["type"] == "message" && e["message"]["role"] == "assistant")
            .expect("assistant message must be persisted");
        assert_eq!(assistant["message"]["stop_reason"], "filtered");
        assert_eq!(assistant["message"]["raw_stop_reason"], "sensitive");
        let (rows, total) = mare_store::index::scan_list(
            std::path::Path::new(&path).parent().unwrap().parent().unwrap(),
            &mare_store::index::Query { kinds: mare_store::index::Kinds::Any, ..Default::default() },
        )
        .unwrap();
        assert_eq!(total, 1, "{indexed}");
        let row = &rows[0];
        assert_eq!(row.message_count, 2, "user + filtered assistant must both be scanned: {indexed}");
        assert_eq!(row.tokens_in, 12);
        assert_eq!(row.tokens_out, 0);

        h.shutdown().await;
    })
    .await
}

/// OpenAI Responses `response.failed` with `error.code = "model_not_found"` and no `message`
/// must preserve the code in `error` and classify as non-retryable `error_kind = "model_not_found"`.
#[tokio::test]
async fn openai_responses_model_not_found_preserves_code_and_kind() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sse = "event: response.failed\n\
data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"model_not_found\"}}}\n\n";
        server.route("/openai", vec![Resp::sse(sse), Resp::sse(sse)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 2 } } })).await;

        let m = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(m["stop_reason"], "error", "{m}");
        assert_eq!(m["error_kind"], "model_not_found", "{m}");
        assert!(m["error"].as_str().is_some_and(|e| e.contains("model_not_found")), "{m}");
        assert_eq!(server.count("/openai"), 1, "model_not_found must not be retried: {m}");

        h.shutdown().await;
    })
    .await
}
