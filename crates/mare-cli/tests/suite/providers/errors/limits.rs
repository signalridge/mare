use super::*;

/// PROV-E1 / others #2: Context overflow patterns across ~15+ providers and non-overflow
/// exclusions (pi `overflow.test.ts:35-161`, opencode `provider-error.test.ts:7-60`,
/// reference implementation).
#[tokio::test]
async fn context_overflow_patterns_cover_providers_and_exclude_rate_limits() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let overflow_msgs = [
            "Prompt too long",                                                                     // z.ai 1261
            "Prompt exceeds max length",                                                           // z.ai CN 1261
            "Prompt 超长",                                                                         // z.ai CN
            "This model's maximum prompt length is 131072 but the request contains 537812",        // xAI
            "Please reduce the length of the messages or completion",                              // Groq
            "The input (516368 tokens) is longer than the model's context length (262144).",       // Together
            "the request exceeds the available context size, try increasing it",                   // llama.cpp
            "tokens to keep from the initial prompt is greater than the context length",           // LM Studio
            "Your request exceeded model token limit: 128000 (requested: 140000)",                 // Kimi For Coding
            "Prompt contains 50000 tokens, too large for model with 32768 maximum context length", // Mistral
            "Range of input length should be [1, 129024]",                                         // DashScope
            "prompt too long; exceeded max context length by 100918 tokens",                       // Ollama
            "Prompt has 256,468 tokens, but the configured context size is 256,000 tokens",        // DS4
            "Requested input length 600010 exceeds maximum input length 131071",                   // DeepInfra
            "`inputs` tokens + `max_new_tokens` must be <= 131073",                                // HF TGI
            "number of input tokens exceeds maximum length",                                       // Amazon Nova
            "This text request is too large for the model's configured input limit.",              // OpenCode Go
            "exceeded this model context window limit",                                            // Cloudflare
            "输入长度超过模型最大上下文限制",                                                      // Chinese
        ];
        let mut compat_resps: Vec<Resp> =
            overflow_msgs.iter().map(|m| Resp::status(400, json!({"error": {"message": m}}).to_string())).collect();
        compat_resps.push(Resp::status(400, ""));
        server.route("/compat", compat_resps);
        server.route("/cerebras", vec![Resp::status(400, "")]);

        // Exclusions: rate limits and Cohere max_tokens validation must NOT be context_overflow.
        let exclusion_msgs = [
            (429, "Throttling error: Too many tokens, please wait before trying again."),
            (400, "max_tokens must be less than or equal to 4096"),
            (429, "Rate limit exceeded, please retry after 30 seconds."),
            (429, "Token usage per minute exceeds the limit of 10000"),
            (429, "Rate limit exceeded: prompt is too long"),
        ];
        let mut anthropic_resps: Vec<Resp> = Vec::new();
        for (status, m) in &exclusion_msgs {
            anthropic_resps.push(
                Resp::status(*status, json!({"type": "error", "error": {"type": "error", "message": m}}).to_string())
                    .header("retry-after", "0"),
            );
            if *status == 429 {
                anthropic_resps.push(Resp::sse(fixture("anthropic.sse")));
            }
        }
        server.route("/anthropic", anthropic_resps);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 },
                    "cerebras": {
                        "base_url": format!("{}/cerebras", server.base),
                        "dialect": "cerebras",
                        "api_key": "test-key",
                        "models": [{ "model_id": "llama-3.3-70b" }]
                    }
                }
            }),
        )
        .await;

        for (idx, expected_msg) in overflow_msgs.iter().enumerate() {
            let msg = stream(&h, "compat/chat-model").await;
            assert_eq!(msg["error_kind"], "context_overflow", "case {idx} ({expected_msg}): {msg}");
        }
        assert_eq!(server.count("/compat"), overflow_msgs.len(), "overflows must not be retried");

        // 1) Bedrock throttling "Too many tokens" -> retried as rate_limit, succeeds on 2nd try
        let m1 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(m1["stop_reason"], "error", "Bedrock throttling should retry and succeed: {m1}");
        // 2) Cohere max_tokens -> invalid, NOT context_overflow
        let m2 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(m2["error_kind"], "invalid", "Cohere max_tokens must not be context_overflow: {m2}");
        // 3) Generic rate limit -> retried as rate_limit, succeeds
        let m3 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(m3["stop_reason"], "error", "rate limit should retry and succeed: {m3}");
        // 4) Minute rate limit with "exceeds the limit of N" -> retried as rate_limit, succeeds
        let m4 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(m4["stop_reason"], "error", "minute rate limit must retry and succeed: {m4}");
        // 5) Rate limit whose message also contains provider overflow wording -> exclusion still wins
        let m5 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(m5["stop_reason"], "error", "rate-limit exclusion must override provider overflow: {m5}");

        // Cerebras bodyless 400 through the real compat provider route -> context_overflow (pi overflow.test.ts:133-139)
        let cerebras_msg = stream(&h, "cerebras/llama-3.3-70b").await;
        assert_eq!(
            cerebras_msg["error_kind"], "context_overflow",
            "Cerebras bodyless 400 must be context_overflow: {cerebras_msg}"
        );
        let deepseek_msg = stream(&h, "compat/chat-model").await;
        assert_eq!(
            deepseek_msg["error_kind"], "invalid",
            "Non-Cerebras bodyless 400 must not be context_overflow: {deepseek_msg}"
        );

        h.shutdown().await;
    })
    .await
}

/// Issue #109: "Input too long: model limit N tokens, requested M tokens" classifies as
/// `context_overflow` without a dedicated error code, while plain 400, generic
/// `invalid_request_error`, and rate-limit responses are not misclassified.
#[tokio::test]
async fn input_too_long_model_limit_classifies_as_context_overflow() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                // 1) "Input too long: model limit ..., requested ..." without error code -> context_overflow
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "message": "Input too long: model limit 131072 tokens, requested 150000 tokens"
                        }
                    })
                    .to_string(),
                ),
                // 2) Same wording under generic `invalid_request_error` -> still context_overflow
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "type": "invalid_request_error",
                            "message": "Input too long: model limit 131072 tokens, requested 150000 tokens"
                        }
                    })
                    .to_string(),
                ),
                // 3) Plain 400 (including non-token parameter length wording) -> invalid
                Resp::status(
                    400,
                    json!({ "error": { "message": "Invalid parameter: field name input too long" } }).to_string(),
                ),
                // 3b) Field character-length 400 with "Input too long for" -> invalid (must not trigger compaction)
                Resp::status(
                    400,
                    json!({ "error": { "message": "Input too long for field name (64 characters)" } }).to_string(),
                ),
                // 4) Generic invalid_request_error -> invalid
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "type": "invalid_request_error",
                            "message": "temperature must be between 0 and 2"
                        }
                    })
                    .to_string(),
                ),
                // 5) Explicit overflow code with generic message -> context_overflow
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "code": "context_length_exceeded",
                            "message": "request rejected"
                        }
                    })
                    .to_string(),
                ),
                // 6) Rate-limit negative case (429 + rate_limit_exceeded) -> retried as rate_limit, not overflow
                Resp::status(
                    429,
                    json!({
                        "error": {
                            "code": "rate_limit_exceeded",
                            "message": "Input too long: model limit 131072 tokens, requested 150000 tokens"
                        }
                    })
                    .to_string(),
                )
                .header("retry-after", "0"),
                Resp::sse(fixture("openai-compat.sse")),
            ],
        );

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": [],
                "providers": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
            }),
        )
        .await;

        let m1 = stream(&h, "compat/chat-model").await;
        assert_eq!(m1["error_kind"], "context_overflow", "model-limit wording must be context_overflow: {m1}");

        let m2 = stream(&h, "compat/chat-model").await;
        assert_eq!(
            m2["error_kind"], "context_overflow",
            "model-limit wording under invalid_request_error must be context_overflow: {m2}"
        );

        let m3 = stream(&h, "compat/chat-model").await;
        assert_eq!(m3["error_kind"], "invalid", "plain 400 must remain invalid: {m3}");

        let m3b = stream(&h, "compat/chat-model").await;
        assert_eq!(
            m3b["error_kind"], "invalid",
            "field character-length 400 ('Input too long for field name (64 characters)') must remain invalid: {m3b}"
        );

        let m4 = stream(&h, "compat/chat-model").await;
        assert_eq!(m4["error_kind"], "invalid", "generic invalid_request_error must remain invalid: {m4}");

        let m5 = stream(&h, "compat/chat-model").await;
        assert_eq!(m5["error_kind"], "context_overflow", "explicit overflow code must be context_overflow: {m5}");

        let m6 = stream(&h, "compat/chat-model").await;
        assert_ne!(
            m6["stop_reason"], "error",
            "429 rate-limit negative case must retry and succeed instead of context_overflow: {m6}"
        );

        // 6 non-retried 400 responses + 2 attempts for the retried 429 = 8 total requests.
        assert_eq!(server.count("/compat"), 8, "only the 429 rate-limit case should be retried");

        h.shutdown().await;
    })
    .await
}

/// #557: llama.cpp / local OpenAI-compatible servers return HTTP 400
/// `{"error":{"message":"Context size has been exceeded.","type":"invalid_request_error"}}`.
/// Follow oh-my-pi's generic local-server pattern so it classifies as `context_overflow`,
/// triggers auto-compaction, and does not misclassify non-overflow context-size parameter errors.
#[tokio::test]
async fn repro_557_llamacpp_context_size_exceeded_classifies_and_compacts() {
    local(async {
        // Part A: LLM:stream classifies llama.cpp and oh-my-pi local-server overflow variants
        // without retrying, while excluding rate limits and non-overflow parameter errors.
        {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let exact_llamacpp = json!({
                "error": {
                    "message": "Context size has been exceeded.",
                    "type": "invalid_request_error"
                }
            })
            .to_string();
            server.route(
                "/compat",
                vec![
                    Resp::status(400, exact_llamacpp),
                    Resp::status(400, json!({"error":{"message":"context length overflow"}}).to_string()),
                    Resp::status(400, json!({"error":{"message":"context size is too small"}}).to_string()),
                    Resp::status(
                        400,
                        json!({"error":{"message":"Invalid context size parameter: must be positive"}}).to_string(),
                    ),
                    Resp::status(
                        429,
                        json!({"error":{"message":"Rate limit exceeded: Context size has been exceeded."}}).to_string(),
                    )
                    .header("retry-after", "0"),
                    Resp::sse(fixture("openai-compat.sse")),
                ],
            );

            let h = provider_host(
                &mut env,
                &server,
                json!({
                    "fallback_models": [],
                    "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
                }),
            )
            .await;

            let m_exact = stream(&h, "compat/chat-model").await;
            assert_eq!(
                m_exact["error_kind"], "context_overflow",
                "#557 exact llama.cpp body must classify as context_overflow: {m_exact}"
            );

            let m_len_ov = stream(&h, "compat/chat-model").await;
            assert_eq!(
                m_len_ov["error_kind"], "context_overflow",
                "#557 'context length overflow' must classify as context_overflow: {m_len_ov}"
            );

            let m_too_small = stream(&h, "compat/chat-model").await;
            assert_eq!(
                m_too_small["error_kind"], "context_overflow",
                "#557 'context size is too small' must classify as context_overflow: {m_too_small}"
            );

            let m_param = stream(&h, "compat/chat-model").await;
            assert_eq!(
                m_param["error_kind"], "invalid",
                "#557 non-overflow context size parameter error must remain invalid: {m_param}"
            );

            let m_rate = stream(&h, "compat/chat-model").await;
            assert_ne!(
                m_rate["stop_reason"], "error",
                "#557 429 rate-limit exclusion must retry and succeed: {m_rate}"
            );

            assert_eq!(server.count("/compat"), 6, "only the 429 rate-limit case should be retried");
            h.shutdown().await;
        }

        // Part B: Agent loop compacts and retries once on the exact llama.cpp 400 error.
        {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let exact_llamacpp = json!({
                "error": {
                    "message": "Context size has been exceeded.",
                    "type": "invalid_request_error"
                }
            })
            .to_string();
            let recovered = compat_events(&[json!({
                "choices": [{ "index": 0, "delta": { "content": "recovered after compaction" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105 }
            })]);
            server.route("/compat", vec![Resp::status(400, exact_llamacpp), Resp::sse(recovered)]);

            let h = provider_host(
                &mut env,
                &server,
                json!({ "model": "compat/chat-model" }),
            )
            .await;
            expose(&h);
            exec(
                &h,
                r#"COMPACTED = 0
                   C.cordis:on("compact/overflow", function()
                     COMPACTED = COMPACTED + 1
                     return { handled = true, succeeded = true, res = { status = "compacted", tokens_before = 0, tokens_after = 0 } }
                   end, { prepend = true })"#,
            )
            .await;

            let result = h.prompt("go", json!({})).await.unwrap();
            let compacted: i64 = eval(&h, "return COMPACTED").await;
            assert_eq!(compacted, 1, "#557 exact llama.cpp 400 must trigger compact/overflow: {result}");
            assert_eq!(server.count("/compat"), 2, "#557 must retry once after compaction");
            assert!(
                result.to_string().contains("recovered after compaction"),
                "#557 prompt must recover after compaction: {result}"
            );
            h.shutdown().await;
        }
    })
    .await
}

/// PROV-E1 / others #2: Silent overflow (z.ai stop with input+cache_read > context_window;
/// Xiaomi MiMo length stop with output==0 and input >= 99% context_window) triggers compaction
/// (pi `overflow.ts:159-175`, `overflow.test.ts:192-234`).
#[tokio::test]
async fn silent_overflow_is_detected_by_agent_loop_and_triggers_compaction() {
    local(async {
        for (case_name, finish_reason, input_tokens, output_tokens) in [
            ("zai_silent_stop", "stop", 130_000, 10),
            ("mimo_filled_length", "length", 127_500, 0),
        ] {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let first = compat_events(&[
                json!({"choices":[{"index":0,"delta":{"content": if finish_reason == "stop" { "partial" } else { "" }},"finish_reason":finish_reason}],"usage":{"prompt_tokens":input_tokens,"completion_tokens":output_tokens,"total_tokens":input_tokens + output_tokens}}),
            ]);
            let second = compat_events(&[
                json!({"choices":[{"index":0,"delta":{"content":"recovered"},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":5,"total_tokens":105}}),
            ]);
            server.route("/compat", vec![Resp::sse(first), Resp::sse(second)]);
            let h = provider_host(&mut env, &server, json!({
                "model": "compat/chat-model",
                "models": { "compat/chat-model": { "context_window": 128000 } }
            })).await;
            expose(&h);
            exec(&h, r#"COMPACTED = 0
                C.cordis:on("compact/overflow", function() COMPACTED = COMPACTED + 1 return { handled = true, succeeded = true, res = { status = "compacted", tokens_before = 0, tokens_after = 0 } } end, { prepend = true })"#).await;
            let result = h.prompt("go", json!({})).await.unwrap();
            let compacted: i64 = eval(&h, "return COMPACTED").await;
            assert_eq!(compacted, 1, "{case_name}: silent overflow must trigger compaction: {result}");
            assert_eq!(server.count("/compat"), 2, "{case_name}: should retry after compaction");
            h.shutdown().await;
        }
    })
    .await
}

/// #417: Silent `stop` overflow with empty visible content must classify as `context_overflow`
/// before empty-reply rejection turns it into a retried `server` error, and trigger compaction.
#[tokio::test]
async fn repro_417_silent_stop_empty_reply_triggers_context_overflow() {
    local(async {
        // Part A: LLM:stream directly must classify as non-retryable `context_overflow` without retry.
        {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let silent_empty_stop = compat_events(&[json!({
                "choices": [{ "index": 0, "delta": { "content": "" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 130_000, "completion_tokens": 0, "total_tokens": 130_000 }
            })]);
            server.route("/compat", vec![Resp::sse(silent_empty_stop)]);
            let h = provider_host(&mut env, &server, json!({
                "models": { "compat/chat-model": { "context_window": 128000 } },
                "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
            })).await;

            let m = stream(&h, "compat/chat-model").await;
            assert_eq!(m["stop_reason"], "error", "#417 silent stop empty reply must error as overflow: {m}");
            assert_eq!(m["error_kind"], "context_overflow", "#417 must classify as context_overflow, not server: {m}");
            assert_eq!(server.count("/compat"), 1, "#417 silent stop overflow must not retry as server error: {m}");
            assert_eq!(m["usage"]["input"], 130_000, "#417 must preserve usage on overflow: {m}");
            h.shutdown().await;
        }

        // Part B: agent prompt flow must trigger compaction and recover cleanly.
        {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let first = compat_events(&[json!({
                "choices": [{ "index": 0, "delta": { "content": "" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 130_000, "completion_tokens": 0, "total_tokens": 130_000 }
            })]);
            let second = compat_events(&[json!({
                "choices": [{ "index": 0, "delta": { "content": "recovered" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105 }
            })]);
            server.route("/compat", vec![Resp::sse(first), Resp::sse(second)]);
            let h = provider_host(&mut env, &server, json!({
                "model": "compat/chat-model",
                "models": { "compat/chat-model": { "context_window": 128000 } }
            })).await;
            expose(&h);
            exec(&h, r#"COMPACTED = 0
                C.cordis:on("compact/overflow", function() COMPACTED = COMPACTED + 1 return { handled = true, succeeded = true, res = { status = "compacted", tokens_before = 0, tokens_after = 0 } } end, { prepend = true })"#).await;
            let result = h.prompt("go", json!({})).await.unwrap();
            let compacted: i64 = eval(&h, "return COMPACTED").await;
            assert_eq!(compacted, 1, "#417 silent stop empty reply must trigger compaction: {result}");
            assert_eq!(server.count("/compat"), 2, "#417 should retry after compaction");
            assert!(
                result.to_string().contains("recovered"),
                "#417 agent prompt must return the recovered reply after compaction: {result}"
            );
            h.shutdown().await;
        }

        // Part C (negative): empty `stop` within `context_window` must still retry as transient server error.
        {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let empty_in_window = compat_events(&[json!({
                "choices": [{ "index": 0, "delta": { "content": "" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 128_000, "completion_tokens": 0, "total_tokens": 128_000 }
            })]);
            let ok = compat_events(&[json!({
                "choices": [{ "index": 0, "delta": { "content": "ok" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105 }
            })]);
            server.route("/compat", vec![Resp::sse(empty_in_window), Resp::sse(ok)]);
            let h = provider_host(&mut env, &server, json!({
                "models": { "compat/chat-model": { "context_window": 128000 } },
                "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
            })).await;

            let m = stream(&h, "compat/chat-model").await;
            assert_ne!(
                m["stop_reason"], "error",
                "#417 empty stop at/below context_window must still retry as transient empty reply: {m}"
            );
            assert_eq!(server.count("/compat"), 2, "#417 in-window empty reply must retry: {m}");
            h.shutdown().await;
        }
    })
    .await
}

/// PROV-E1: When 400 says the prompt fits in context_window and only prompt + max_tokens
/// exceeds the window, retry once with max_tokens = remaining window instead of compacting
#[tokio::test]
async fn max_tokens_exceeding_remaining_window_retries_with_remaining_room() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let too_high_cap = json!({
            "error": {
                "message": "This model's maximum context length is 1000000 tokens. However, you requested 1100000 tokens (706784 in the messages, 393216 in the completion). Please reduce the length of the messages or completion.",
                "type": "invalid_request_error",
                "code": "invalid_request_error"
            }
        });
        let small_valid_room = json!({
            "error": {
                "message": "This model's maximum context length is 1000000 tokens. However, you requested 1380000 tokens (996000 in the messages, 384000 in the completion).",
                "type": "invalid_request_error"
            }
        });
        let too_little_room = json!({
            "error": {
                "message": "This model's maximum context length is 1000000 tokens. However, you requested 1380000 tokens (999500 in the messages, 380500 in the completion).",
                "type": "invalid_request_error"
            }
        });
        server.route(
            "/compat",
            vec![
                Resp::status(400, too_high_cap.to_string()),
                Resp::sse(fixture("openai-compat.sse")),
                Resp::status(400, small_valid_room.to_string()),
                Resp::sse(fixture("openai-compat.sse")),
                Resp::status(400, too_little_room.to_string()),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;

        let msg = stream(&h, "compat/reasoner-model").await;
        assert_ne!(msg["stop_reason"], "error", "should retry with remaining window and succeed: {msg}");
        assert_eq!(server.count("/compat"), 2, "must retry once with capped max_tokens");
        let reqs = server.requests();
        let second_body: Value = serde_json::from_str(&reqs[1].body).unwrap();
        assert_eq!(second_body["max_tokens"], 293216, "second request must cap max_tokens to 1000000 - 706784");

        // Room < 8192 but valid (4000 left) must ALSO retry with capped max_tokens = 4000
        let msg_4k = stream(&h, "compat/reasoner-model").await;
        assert_ne!(msg_4k["stop_reason"], "error", "4000 remaining room must retry and succeed: {msg_4k}");
        assert_eq!(server.count("/compat"), 4, "4000 remaining room must retry once");
        let reqs = server.requests();
        let fourth_body: Value = serde_json::from_str(&reqs[3].body).unwrap();
        assert_eq!(fourth_body["max_tokens"], 4000, "fourth request must cap max_tokens to 4000");

        // Genuinely tiny room (500 left) must NOT retry and must surface as context_overflow
        let overflow = stream(&h, "compat/reasoner-model").await;
        assert_eq!(overflow["error_kind"], "context_overflow", "{overflow}");
        assert_eq!(server.count("/compat"), 5, "tiny room (500) must not retry");
        h.shutdown().await;
    })
    .await
}

/// PROV-E1: Chinese quota/rate-limit wording and per-minute 429 vs quota
#[tokio::test]
async fn chinese_error_wording_and_per_minute_429_classification() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                // 1) DashScope 429 TPM rate limit with "Allocated quota exceeded" -> rate_limit (retryable)
                Resp::status(
                    429,
                    r#"{"error":{"message":"Allocated quota exceeded, please increase your quota limit."}}"#,
                )
                .header("retry-after", "0"),
                Resp::sse(fixture("openai-compat.sse")),
                // 2) Chinese rate limit -> rate_limit (retryable)
                Resp::status(429, r#"{"error":{"message":"请求过于频繁，超出TPM限制，请稍后重试"}}"#)
                    .header("retry-after", "0"),
                Resp::sse(fixture("openai-compat.sse")),
                // 3) Chinese balance exhausted -> quota (non-retryable)
                Resp::status(429, r#"{"error":{"message":"账户余额不足，请充值后重试"}}"#),
                // 4) 429 with longer window ("per minute" + "in 2 hours") -> quota (non-retryable)
                Resp::status(429, r#"{"error":{"message":"rate limit per minute exceeded, quota resets in 2 hours"}}"#),
                // 5) 429 with OpenAI quota-exhaustion wording (plan and billing details) -> quota
                Resp::status(429, r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details."}}"#),
                // 6) 429 with type="insufficient_quota" and NO code (compat gateway) -> quota (non-retryable)
                Resp::status(429, r#"{"error":{"message":"Quota exceeded for this organization","type":"insufficient_quota"}}"#),
                // 7) 429 minute rate limit that also mentions "check billing" -> rate_limit (retryable)
                Resp::status(429, r#"{"error":{"message":"Rate limit per minute exceeded, please check billing settings and retry"}}"#)
                    .header("retry-after", "0"),
                Resp::sse(fixture("openai-compat.sse")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
            }),
        )
        .await;

        let m1 = stream(&h, "compat/chat-model").await;
        assert_ne!(m1["stop_reason"], "error", "DashScope 429 Allocated quota exceeded must retry: {m1}");

        let m2 = stream(&h, "compat/chat-model").await;
        assert_ne!(m2["stop_reason"], "error", "Chinese TPM rate limit must retry: {m2}");

        let m3 = stream(&h, "compat/chat-model").await;
        assert_eq!(m3["error_kind"], "quota", "Chinese 余额不足 must be non-retryable quota: {m3}");

        let m4 = stream(&h, "compat/chat-model").await;
        assert_eq!(m4["error_kind"], "quota", "429 with longer window (hours) must be quota: {m4}");

        let m5 = stream(&h, "compat/chat-model").await;
        assert_eq!(m5["error_kind"], "quota", "429 exceeded your current quota must be quota: {m5}");

        let m6 = stream(&h, "compat/chat-model").await;
        assert_eq!(m6["error_kind"], "quota", "429 with type=insufficient_quota and no code must be quota: {m6}");

        let m7 = stream(&h, "compat/chat-model").await;
        assert_ne!(m7["stop_reason"], "error", "429 minute rate with check billing must still retry: {m7}");

        assert_eq!(server.count("/compat"), 10);
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 / others #11: HTTP 413 payload_too_large triggers offload_images downgrade in agent loop
/// and retries when images are present; fails immediately when no images exist
/// (Kimi `media-degrade.ts:1-80`).
#[tokio::test]
async fn payload_too_large_413_offloads_images_and_retries() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route(
            "/compat",
            vec![
                // 1) request_too_large byte limit 413 -> payload_too_large -> offload_images (Kimi errors.test.ts:433)
                Resp::status(
                    413,
                    r#"{"error":{"message":"request_too_large: Request exceeds the maximum allowed number of bytes"}}"#,
                ),
                Resp::sse(ok_sse.clone()),
                // 2) 413 with explicit token-overflow wording -> context_overflow -> compact (Kimi errors.test.ts:447)
                Resp::status(413, r#"{"error":{"message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#),
                Resp::sse(ok_sse),
                // 3) 413 with 0 images to offload -> error stands
                Resp::status(413, r#"{"error":{"message":"Request Entity Too Large"}}"#),
            ],
        );
        let h = provider_host(&mut env, &server, json!({"model": "compat/chat-model"})).await;
        expose(&h);
        exec(
            &h,
            r#"OFFLOAD_CALLS = 0
            COMPACT_CALLS = 0
            K = C.cordis:get("compact")
            K.offload_images = function(_, opts)
                OFFLOAD_CALLS = OFFLOAD_CALLS + 1
                if OFFLOAD_CALLS == 1 then return 2 end
                return 0
            end
            C.cordis:on("compact/overflow", function()
                COMPACT_CALLS = COMPACT_CALLS + 1
                return { handled = true, succeeded = true, res = { status = "compacted", tokens_before = 0, tokens_after = 0 } }
            end, { prepend = true })"#,
        )
        .await;

        let ok = h.prompt("with images", json!({})).await.unwrap();
        assert_eq!(eval::<i64>(&h, "return OFFLOAD_CALLS").await, 1);
        assert_eq!(eval::<i64>(&h, "return COMPACT_CALLS").await, 0);
        assert_eq!(server.count("/compat"), 2, "413 request_too_large with offloaded images must retry: {ok}");

        let ok_token = h.prompt("token overflow 413", json!({})).await.unwrap();
        assert_eq!(
            eval::<i64>(&h, "return COMPACT_CALLS").await,
            1,
            "token-overflow 413 must trigger compaction: {ok_token}"
        );
        assert_eq!(eval::<i64>(&h, "return OFFLOAD_CALLS").await, 1, "token-overflow 413 must not call offload_images");
        assert_eq!(server.count("/compat"), 4, "token-overflow 413 must retry after compaction");

        // Third turn: no images left to offload (offload_images returns 0) -> error stands
        let err = h.prompt("no images", json!({})).await.unwrap();
        assert!(err.to_string().contains("413") || err.to_string().contains("too large"), "{err}");
        assert_eq!(server.count("/compat"), 5, "413 with 0 offloaded images must not retry");
        h.shutdown().await;
    })
    .await
}

/// PROV-E1: Empty response with stop_reason == "length" (thinking exhausted
/// max_tokens) must NOT be retried with the same parameters.
#[tokio::test]
async fn thinking_exhaustion_empty_length_response_does_not_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let empty_length = compat_events(&[
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"thinking forever..."},"finish_reason":"length"}]}),
        ]);
        server.route("/compat", vec![Resp::sse(empty_length)]);
        let h = provider_host(&mut env, &server, json!({
            "providers": { "llm": { "retries": 2, "retry_base_ms": 1, "retry_max_ms": 2 } }
        })).await;

        let msg = stream(&h, "compat/reasoner-model").await;
        assert_eq!(msg["stop_reason"], "error", "{msg}");
        assert_ne!(msg["error_kind"], "server", "thinking exhaustion must not be classified as retryable server: {msg}");
        assert_eq!(server.count("/compat"), 1, "empty length response must not retry with same max_tokens");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn llm_errors_classify_stream_stalled_slow_down_and_402_billing_vs_in_flight() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route(
            "/compat",
            vec![
                // 1) HTTP 402 OpenRouter in-flight credit reservation -> retryable rate_limit, succeeds on retry
                Resp::status(
                    402,
                    r#"{"error":{"message":"This request would exceed your available credits given your current in-flight requests. Retry after in-flight requests settle."}}"#,
                ),
                Resp::sse(ok_sse.clone()),
                // 2) HTTP 402 billing error -> non-retryable quota, triggers fallback_models to openai
                Resp::status(
                    402,
                    r#"{"error":{"type":"billing_error","code":"billing_not_configured","message":"Billing verification failed"}}"#,
                ),
                // 3) HTTP 402 requires more credits -> non-retryable quota
                Resp::status(
                    402,
                    r#"{"error":{"message":"This request requires more credits, or fewer max_tokens."}}"#,
                ),
                // 4) HTTP 402 subscription-only message (not billing exhaustion) -> invalid (no fallback)
                Resp::status(
                    402,
                    r#"{"error":{"message":"Pro subscription required to use this model."}}"#,
                ),
            ],
        );
        server.route("/openai", vec![Resp::sse(responses_text("fallback-ok"))]);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": ["openai/gpt-6.1-terra"],
                "plugins": {
                    "llm": {
                        "retries": 1,
                        "retry_base_ms": 1,
                        "retry_max_ms": 2
                    }
                }
            }),
        )
        .await;

        // Unit-level classification checks via llm.errors
        let unit_ok: bool = eval(
            &h,
            r#"
            local E = require("llm.errors")
            for _, msg in ipairs({
                "stream stall while waiting for event",
                "Anthropic stream stalled while waiting for the next event",
                "Provider stream stalls while waiting",
                "Provider stream stalling mid-turn",
            }) do
                local k, r = E.classify({ message = msg })
                assert(k == "transport" and r == true, msg .. " -> " .. tostring(k) .. "," .. tostring(r))
            end
            for _, msg in ipairs({ "stream stallone", "upstream stalled" }) do
                local _, r = E.classify({ message = msg })
                assert(r == false, "must not match non-boundary wording: " .. msg)
            end
            local _, r400 = E.classify({ status = 400, message = "Anthropic stream stalled while waiting" })
            assert(r400 == false, "HTTP 400 must not become retryable")

            local kr, rr = E.classify({ message = "request rate increased too quickly" })
            assert(kr == "rate_limit" and rr == true, "rate increased too quickly -> " .. tostring(kr))
            local ks, rs = E.classify({ message = "slow_down: please back off" })
            assert(ks == "overloaded" and rs == true, "slow_down -> " .. tostring(ks))

            local k_empty402, r_empty402 = E.classify({ status = 402, message = "" })
            assert(k_empty402 == "quota" and r_empty402 == false, "empty 402 -> " .. tostring(k_empty402))
            return true
            "#,
        )
        .await;
        assert!(unit_ok);

        // 1) 402 in-flight credit reservation retries and succeeds on primary model
        let m1 = stream(&h, "compat/chat-model").await;
        assert_ne!(m1["stop_reason"], "error", "402 in-flight reservation must retry: {m1}");
        assert_eq!(m1["provider_id"], "compat", "should succeed on retry without fallback: {m1}");

        // 2) 402 billing_error classifies as quota and triggers fallback_models
        let m2 = stream(&h, "compat/chat-model").await;
        assert_ne!(m2["stop_reason"], "error", "402 billing_error must fall back: {m2}");
        assert_eq!(m2["provider_id"], "openai", "expected fallback to openai: {m2}");

        // 3) 402 requires more credits -> quota (disable fallback to observe exact error_kind)
        exec(&h, r#"mare.config.fallback_models = {}"#).await;
        let m3 = stream(&h, "compat/chat-model").await;
        assert_eq!(m3["stop_reason"], "error", "{m3}");
        assert_eq!(m3["error_kind"], "quota", "402 requires more credits must be quota: {m3}");

        // 4) 402 subscription-only -> invalid (not quota)
        let m4 = stream(&h, "compat/chat-model").await;
        assert_eq!(m4["stop_reason"], "error", "{m4}");
        assert_eq!(m4["error_kind"], "invalid", "402 subscription-only must stay invalid: {m4}");

        assert_eq!(server.count("/compat"), 5);
        h.shutdown().await;
    })
    .await
}

/// Issue #90: HTTP 400 effort refusals preserve the vendor's `"Supported values are …"` wording
/// and append a `/effort` guidance hint without mutating model capabilities (no automatic
/// learning), while non-effort parameter refusals (`text.verbosity`, unrelated values) are left
/// untouched.
#[tokio::test]
async fn effort_400_refusal_surfaces_supported_values_without_mutating_model() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                // 1) OpenAI-style 400 with param=reasoning.effort and inline "Supported values are"
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "message": "Unsupported value: 'high' is not supported with the 'gpt-6-luna' model. Supported values are: 'none', 'low', and 'medium'.",
                            "type": "invalid_request_error",
                            "param": "reasoning.effort",
                            "code": "unsupported_value"
                        }
                    })
                    .to_string(),
                ),
                // 2) Vendor puts "Supported values are" only in another JSON field (raw body), not error.message
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "message": "Invalid reasoning_effort value",
                            "param": "reasoning_effort"
                        },
                        "detail": "Supported values are: 'low', 'medium'."
                    })
                    .to_string(),
                ),
                // 3) Plan restriction on reasoning.effort without "Supported values are"
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "message": "reasoning.effort 'xhigh' is not available on your plan",
                            "param": "reasoning.effort"
                        }
                    })
                    .to_string(),
                ),
                // 4) Non-effort param (text.verbosity) with identical "Unsupported value" wording -> NOT effort refusal
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "message": "Unsupported value: 'high' is not supported. Supported values are: 'low', 'medium'.",
                            "param": "text.verbosity"
                        }
                    })
                    .to_string(),
                ),
                // 5) Missing param with non-effort value -> NOT effort refusal
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "message": "Unsupported value: 'xml' is not supported with this model."
                        }
                    })
                    .to_string(),
                ),
                // 6) Missing param with effort-like word ('high') targeting verbosity -> NOT effort refusal
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "message": "Unsupported value: 'high' is not supported for verbosity. Supported values are: 'low', 'medium'."
                        }
                    })
                    .to_string(),
                ),
                // 7) Missing param but error text explicitly names reasoning_effort -> IS effort refusal
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "message": "Invalid reasoning_effort: unsupported value 'high' is not supported. Supported values are: 'low', 'medium'."
                        }
                    })
                    .to_string(),
                ),
            ],
        );

        let h = provider_host(&mut env, &server, json!({})).await;
        global(&h, "LLM", h.service_table("llm").unwrap());

        let efforts_before: String =
            eval(&h, r#"return mare.json.encode(LLM:resolve("compat/reasoner-model").efforts)"#).await;

        let m1 = stream(&h, "compat/reasoner-model").await;
        assert_eq!(m1["stop_reason"], "error", "{m1}");
        assert_eq!(m1["error_kind"], "invalid", "{m1}");
        let e1 = m1["error"].as_str().unwrap_or("");
        assert!(e1.contains("Supported values are: 'none', 'low', and 'medium'"), "must keep supported values: {e1}");
        assert!(e1.contains("/effort"), "must append /effort hint: {e1}");

        // Must NOT mutate model efforts (no automatic learning).
        let efforts_after: String =
            eval(&h, r#"return mare.json.encode(LLM:resolve("compat/reasoner-model").efforts)"#).await;
        assert_eq!(efforts_after, efforts_before, "400 effort refusal must not mutate model efforts");

        let m2 = stream(&h, "compat/reasoner-model").await;
        assert_eq!(m2["error_kind"], "invalid", "{m2}");
        let e2 = m2["error"].as_str().unwrap_or("");
        assert!(e2.contains("Supported values are: 'low', 'medium'"), "must surface supported values from body: {e2}");
        assert!(e2.contains("/effort"), "must append /effort hint: {e2}");

        let m3 = stream(&h, "compat/reasoner-model").await;
        assert_eq!(m3["error_kind"], "invalid", "{m3}");
        let e3 = m3["error"].as_str().unwrap_or("");
        assert!(e3.contains("/effort"), "must append /effort hint on plan refusal: {e3}");

        let m4 = stream(&h, "compat/reasoner-model").await;
        assert_eq!(m4["error_kind"], "invalid", "{m4}");
        let e4 = m4["error"].as_str().unwrap_or("");
        assert!(!e4.contains("/effort"), "text.verbosity refusal must not get /effort hint: {e4}");

        let m5 = stream(&h, "compat/reasoner-model").await;
        assert_eq!(m5["error_kind"], "invalid", "{m5}");
        let e5 = m5["error"].as_str().unwrap_or("");
        assert!(!e5.contains("/effort"), "non-effort value refusal must not get /effort hint: {e5}");

        let m6 = stream(&h, "compat/reasoner-model").await;
        assert_eq!(m6["error_kind"], "invalid", "{m6}");
        let e6 = m6["error"].as_str().unwrap_or("");
        assert!(
            !e6.contains("/effort"),
            "missing-param verbosity refusal with 'high' must not get /effort hint: {e6}"
        );

        let m7 = stream(&h, "compat/reasoner-model").await;
        assert_eq!(m7["error_kind"], "invalid", "{m7}");
        let e7 = m7["error"].as_str().unwrap_or("");
        assert!(e7.contains("Supported values are: 'low', 'medium'"), "must keep supported values: {e7}");
        assert!(e7.contains("/effort"), "missing-param error naming reasoning_effort must get /effort hint: {e7}");

        assert_eq!(server.count("/compat"), 7, "400 effort refusals must not retry");
        h.shutdown().await;
    })
    .await
}

/// #271 (DashScope): DashScope short-window 429 throttle carrying `code/type = "insufficient_quota"`
/// with "Allocated quota exceeded, please increase your quota limit." must retry and recover.
#[tokio::test]
async fn repro_271_dashscope_short_window_insufficient_quota_retries() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route(
            "/dashscope",
            vec![
                Resp::status(
                    429,
                    r#"{"error":{"code":"insufficient_quota","type":"insufficient_quota","message":"Allocated quota exceeded, please increase your quota limit."}}"#,
                )
                .header("retry-after", "0"),
                Resp::sse(ok_sse),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "dashscope": {
                        "base_url": format!("{}/dashscope", server.base),
                        "dialect": "qwen",
                        "no_key": true,
                        "models": [{ "model_id": "qwen3-coder-plus" }]
                    }
                },
                "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
            }),
        )
        .await;

        let msg = stream(&h, "dashscope/qwen3-coder-plus").await;
        assert_ne!(
            msg["stop_reason"], "error",
            "DashScope short-window 429 throttle with code=insufficient_quota should retry: {msg}"
        );
        assert_eq!(server.count("/dashscope"), 2, "DashScope throttle must retry once: {msg}");
        h.shutdown().await;
    })
    .await
}

/// #271 (Zhipu): Zhipu 5-hour quota code `1308` ("已达到 5 小时使用上限...") must not retry as rate_limit.
#[tokio::test]
async fn repro_271_zhipu_five_hour_1308_quota_does_not_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route(
            "/zhipu",
            vec![
                Resp::status(
                    429,
                    r#"{"error":{"code":"1308","message":"已达到 5 小时使用上限，请于 2026-01-01 12:00:00 后重试"}}"#,
                )
                .header("retry-after", "0"),
                Resp::sse(ok_sse),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "zhipu-cn": {
                        "base_url": format!("{}/zhipu", server.base),
                        "no_key": true
                    }
                },
                "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
            }),
        )
        .await;

        let msg = stream(&h, "zhipu-cn/glm-5.3").await;
        assert_eq!(msg["stop_reason"], "error", "{msg}");
        assert_eq!(msg["error_kind"], "quota", "{msg}");
        assert_eq!(
            server.count("/zhipu"),
            1,
            "Zhipu 5-hour 1308 quota must not be retried as a transient rate limit: {msg}"
        );
        h.shutdown().await;
    })
    .await
}

/// #312: Gemini 429 `RESOURCE_EXHAUSTED` with generic quota/billing prose (OpenCode #66045),
/// per-minute `QuotaFailure`, and `RetryInfo.retryDelay = "0.05s"` must classify as `rate_limit`
/// and honor the server delay.
#[tokio::test]
async fn repro_312_gemini_retry_info_short_window_quota_honors_delay() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let body = json!({
            "error": {
                "code": 429,
                "message": "You exceeded your current quota, please check your plan and billing details. For more information on this error, head to: https://ai.google.dev/gemini-api/docs/rate-limits.",
                "status": "RESOURCE_EXHAUSTED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{
                            "quotaMetric": "generativelanguage.googleapis.com/generate_content_paid_tier_input_token_count",
                            "quotaId": "GenerateContentInputTokensPerModelPerMinute-PaidTier"
                        }]
                    },
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "0.05s"
                    }
                ]
            }
        })
        .to_string();
        server.route(
            "/google",
            vec![Resp::status(429, body), Resp::sse(fixture("google.sse"))],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } } }),
        )
        .await;
        expose(&h);
        exec(
            &h,
            r#"RETRY_DELAYS = {}
            C.cordis:on("llm/retry", function(ev) RETRY_DELAYS[#RETRY_DELAYS + 1] = ev.delay_ms end)"#,
        )
        .await;

        let started = std::time::Instant::now();
        let msg = stream(&h, "google/gemini-2.5-pro").await;
        let elapsed = started.elapsed();
        let (retry_count, first_delay_ms): (i64, i64) =
            eval(&h, "return #RETRY_DELAYS, RETRY_DELAYS[1] or -1").await;
        assert_ne!(
            msg["stop_reason"], "error",
            "short-window Gemini per-minute QuotaFailure + RetryInfo should retry and succeed even with generic billing prose, got: {msg}"
        );
        assert_eq!(server.count("/google"), 2, "Gemini short-window 429 must retry: {msg}");
        assert_eq!(
            (retry_count, first_delay_ms),
            (1, 50),
            "llm/retry event must report exact RetryInfo delay (50ms)"
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(40),
            "retry must honor RetryInfo.retryDelay (0.05s = 50ms), elapsed: {elapsed:?}"
        );
        h.shutdown().await;
    })
    .await
}

/// #271 (preservations): DashScope billing/free-tier `insufficient_quota` and non-DashScope
/// `insufficient_quota` remain terminal `quota`, while generic Zhipu 429 throttles still retry.
#[tokio::test]
async fn repro_271_preserves_billing_quota_and_generic_429() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route(
            "/dashscope",
            vec![
                // 1) DashScope billing quota without token-limit doc anchor -> terminal quota
                Resp::status(
                    429,
                    r#"{"error":{"code":"insufficient_quota","type":"insufficient_quota","message":"You exceeded your current quota, please check your plan and billing details."}}"#,
                )
                .header("retry-after", "0"),
                // 2) DashScope permanent free-tier exhaustion -> terminal quota
                Resp::status(
                    429,
                    r#"{"error":{"code":"insufficient_quota","type":"insufficient_quota","message":"Free allocated quota exceeded."}}"#,
                )
                .header("retry-after", "0"),
            ],
        );
        server.route(
            "/compat",
            vec![
                // 3) Non-DashScope provider carrying the same wording + insufficient_quota -> terminal quota
                Resp::status(
                    429,
                    r#"{"error":{"code":"insufficient_quota","type":"insufficient_quota","message":"Allocated quota exceeded, please increase your quota limit."}}"#,
                )
                .header("retry-after", "0"),
            ],
        );
        server.route(
            "/zhipu",
            vec![
                // 4) Generic Zhipu 429 throttle (code 1302) -> still retries and succeeds
                Resp::status(
                    429,
                    r#"{"error":{"code":"1302","message":"Too many requests, please retry later."}}"#,
                )
                .header("retry-after", "0"),
                Resp::sse(ok_sse),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "dashscope": {
                        "base_url": format!("{}/dashscope", server.base),
                        "dialect": "qwen",
                        "no_key": true,
                        "models": [{ "model_id": "qwen3-coder-plus" }]
                    },
                    "zhipu-cn": {
                        "base_url": format!("{}/zhipu", server.base),
                        "no_key": true
                    }
                },
                "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
            }),
        )
        .await;

        let ds_account_quota = stream(&h, "dashscope/qwen3-coder-plus").await;
        assert_eq!(ds_account_quota["stop_reason"], "error", "{ds_account_quota}");
        assert_eq!(ds_account_quota["error_kind"], "quota", "{ds_account_quota}");

        let ds_free = stream(&h, "dashscope/qwen3-coder-plus").await;
        assert_eq!(ds_free["stop_reason"], "error", "{ds_free}");
        assert_eq!(ds_free["error_kind"], "quota", "{ds_free}");
        assert_eq!(server.count("/dashscope"), 2, "DashScope billing/free-tier cases must not retry");

        let non_ds = stream(&h, "compat/chat-model").await;
        assert_eq!(non_ds["stop_reason"], "error", "{non_ds}");
        assert_eq!(non_ds["error_kind"], "quota", "{non_ds}");
        assert_eq!(server.count("/compat"), 1, "non-DashScope insufficient_quota must remain terminal");

        let zhipu_429 = stream(&h, "zhipu-cn/glm-5.3").await;
        assert_ne!(zhipu_429["stop_reason"], "error", "generic Zhipu 429 must still retry: {zhipu_429}");
        assert_eq!(server.count("/zhipu"), 2, "generic Zhipu 429 must retry once");

        h.shutdown().await;
    })
    .await
}

/// #312 (terminal & budget cases): Gemini daily/zero-allowance `QuotaFailure` remains terminal
/// even with a short `RetryInfo`, over-budget `RetryInfo` surfaces `retry_delay_too_long` without
/// sleeping, and mid-stream SSE `QuotaFailure` + `RetryInfo` honors the delay and retries.
#[tokio::test]
async fn repro_312_gemini_long_window_zero_quota_over_budget_and_sse() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        let daily_body = json!({
            "error": {
                "code": 429,
                "message": "Quota exceeded",
                "status": "RESOURCE_EXHAUSTED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{
                            "quotaMetric": "generativelanguage.googleapis.com/generate_requests_per_model_per_day",
                            "quotaId": "GenerateRequestsPerDayPerProjectPerModel-FreeTier"
                        }]
                    },
                    { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "0.05s" }
                ]
            }
        })
        .to_string();

        let zero_quota_body = json!({
            "error": {
                "code": 429,
                "message": "Quota exceeded",
                "status": "RESOURCE_EXHAUSTED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{
                            "quotaId": "GenerateContentInputTokensPerModelPerMinute-FreeTier",
                            "quotaValue": "0"
                        }]
                    },
                    { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "0.05s" }
                ]
            }
        })
        .to_string();

        let spending_cap_body = json!({
            "error": {
                "code": 429,
                "message": "Your project has exceeded its monthly spending cap.",
                "status": "RESOURCE_EXHAUSTED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "QUOTA_EXHAUSTED"
                    }
                ]
            }
        })
        .to_string();

        let over_budget_body = json!({
            "error": {
                "code": 429,
                "message": "Quota exceeded",
                "status": "RESOURCE_EXHAUSTED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{
                            "quotaId": "GenerateContentInputTokensPerModelPerMinute-PaidTier"
                        }]
                    },
                    { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "120s" }
                ]
            }
        })
        .to_string();

        let sse_short_window = format!(
            "data: {}\n\n",
            json!({
                "error": {
                    "code": 429,
                    "message": "Quota exceeded",
                    "status": "RESOURCE_EXHAUSTED",
                    "details": [
                        {
                            "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                            "violations": [{
                                "quotaId": "GenerateContentInputTokensPerModelPerMinute-PaidTier"
                            }]
                        },
                        { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "0.05s" }
                    ]
                }
            })
        );

        server.route(
            "/google",
            vec![
                Resp::status(429, daily_body),
                Resp::status(429, zero_quota_body),
                Resp::status(429, spending_cap_body),
                Resp::status(429, over_budget_body),
                Resp::sse(sse_short_window),
                Resp::sse(fixture("google.sse")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } } }),
        )
        .await;

        let daily = stream(&h, "google/gemini-2.5-pro").await;
        assert_eq!(daily["stop_reason"], "error", "{daily}");
        assert_eq!(daily["error_kind"], "quota", "daily QuotaFailure must remain terminal: {daily}");

        let zero = stream(&h, "google/gemini-2.5-pro").await;
        assert_eq!(zero["stop_reason"], "error", "{zero}");
        assert_eq!(zero["error_kind"], "quota", "zero-entitlement QuotaFailure must remain terminal: {zero}");

        let spending_cap = stream(&h, "google/gemini-2.5-pro").await;
        assert_eq!(spending_cap["stop_reason"], "error", "{spending_cap}");
        assert_eq!(
            spending_cap["error_kind"], "quota",
            "ErrorInfo QUOTA_EXHAUSTED spending cap must remain terminal: {spending_cap}"
        );

        let started_cap = std::time::Instant::now();
        let over_budget = stream(&h, "google/gemini-2.5-pro").await;
        assert_eq!(over_budget["stop_reason"], "error", "{over_budget}");
        assert_eq!(
            over_budget["error_kind"], "retry_delay_too_long",
            "RetryInfo exceeding retry_after_max_ms must respect retry budget: {over_budget}"
        );
        assert!(
            started_cap.elapsed() < std::time::Duration::from_secs(2),
            "over-budget RetryInfo must fail fast without sleeping"
        );

        let started_sse = std::time::Instant::now();
        let sse_ok = stream(&h, "google/gemini-2.5-pro").await;
        assert_ne!(
            sse_ok["stop_reason"], "error",
            "mid-stream SSE per-minute QuotaFailure + RetryInfo should retry and succeed: {sse_ok}"
        );
        assert!(
            started_sse.elapsed() >= std::time::Duration::from_millis(40),
            "mid-stream SSE retry must honor RetryInfo.retryDelay"
        );
        // 4 non-retried errors + 2 attempts for the retried SSE = 6 total requests.
        assert_eq!(server.count("/google"), 6);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_612_http_403_subscription_usage_limits_classify_as_quota() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let cmd_flag = env.cwd.join("cmd_auth_rerun.txt");
        let cmd_script = format!("printf x >> '{}' && echo test-cmd-key", cmd_flag.display());

        server.route(
            "/compat",
            vec![
                Resp::status(403, r#"{"error":{"message":"You've reached your 5-hour usage limit"}}"#),
                Resp::status(403, r#"{"error":{"message":"You've reached your usage limit for this billing cycle"}}"#),
                Resp::status(403, r#"{"error":{"message":"Invalid API key"}}"#),
            ],
        );

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "compat": {
                        "api_key": { "cmd": ["sh", "-c", cmd_script], "refresh_interval_ms": 600000 }
                    }
                },
                "plugins": {
                    "llm": { "retries": 2, "retry_base_ms": 1, "retry_max_ms": 2 }
                }
            }),
        )
        .await;

        let five_hour = stream(&h, "compat/chat-model").await;
        assert_eq!(five_hour["stop_reason"], "error", "{five_hour}");
        assert_eq!(five_hour["error_kind"], "quota", "5-hour usage limit 403 must be quota: {five_hour}");

        let cycle_reply = stream(&h, "compat/chat-model").await;
        assert_eq!(cycle_reply["stop_reason"], "error", "{cycle_reply}");
        assert_eq!(cycle_reply["error_kind"], "quota", "billing cycle usage limit 403 must be quota: {cycle_reply}");

        // Neither quota 403 should trigger command-credential re-acquisition (1 initial run only).
        assert_eq!(
            std::fs::read_to_string(&cmd_flag).unwrap_or_default().len(),
            1,
            "403 quota errors must not re-run credential command"
        );

        // Real 403 auth failure still classifies as auth.
        let real_auth = stream(&h, "compat/chat-model").await;
        assert_eq!(real_auth["stop_reason"], "error", "{real_auth}");
        assert_eq!(real_auth["error_kind"], "auth", "real 403 auth error must remain auth: {real_auth}");

        assert_eq!(server.count("/compat"), 4, "quota 403s must not retry, real 403 retries once on cmd refresh");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_612_ambiguous_auth_and_short_window_usage_limit_not_misclassified_as_quota() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                Resp::status(403, r#"{"error":{"message":"You do not have permission to view usage limits"}}"#),
                Resp::status(
                    403,
                    r#"{"error":{"message":"API key expired; rotate the key every 24 hours to avoid access limitations"}}"#,
                ),
                Resp::status(403, r#"{"error":{"message":"Permission denied: insufficient billing cycle permissions"}}"#),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Usage limit resets in 5 hours; this endpoint is not available for your plan"}}"#,
                ),
                Resp::status(403, r#"{"error":{"message":"Your usage limit has not been reached; it resets in 5 hours"}}"#),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Daily report generation failed because the deadline was exceeded. Check your usage limits."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Access denied: your daily usage limit will be reached tomorrow"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Access denied: unless your daily usage limit is exhausted"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Access denied: if your daily usage limit is exhausted, and your monthly quota is depleted"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Access denied: your per-minute quota (not your daily quota) is exhausted"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"code":"usage_limit_reached","message":"Rate limit exceeded: per-minute limit"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"code":"usage_limit_reached","message":"Your usage limit has not been reached."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"code":"usage_limit_reached","message":"Not sure whether your daily usage limit is reached."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"code":"usage_limit_reached","message":"If your daily usage limit is exhausted: please wait."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"You've reached your daily usage limitation settings"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Your daily usage limit is exhausted? Contact support."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Your daily usage limit is exhausted only if your plan is active"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"If the following is true: your daily usage limit is exhausted, access may be denied."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"code":"usage_limit_reached","message":"Your usage limit (per-second) has been reached"}}"#,
                ),
                Resp::status(403, r#"{"error":{"message":"Your daily usage limit (not) reached"}}"#),
                Resp::status(403, r#"{"error":{"message":"Subscription allowance unavailable"}}"#),
                Resp::status(
                    403,
                    r#"{"error":{"code":"usage_limit_reached","message":"Your usage limit has not been reached because your plan was renewed."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"type":"usage_limit_reached","message":"Your usage limit has not been reached because your plan was renewed."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"If access is denied because your daily usage limit is exhausted, contact support."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Your daily usage limit (if the report is accurate) has been reached"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"code":"usage_limit_reached","message":"Your daily usage limit (if the report is accurate) has been reached"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Your daily usage limit (possibly) has been reached"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"type":"usage_limit_reached","message":"Your daily usage limit (possibly) has been reached"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"code":"usage_limit_reached","message":"Your 5-minute usage limit has been reached"}}"#,
                ),
                Resp::status(403, r#"{"error":{"message":"You've reached your 5-minute usage limit"}}"#),
                Resp::status(403, r#"{"error":{"message":"You've reached your 5-second usage limit"}}"#),
                Resp::status(
                    403,
                    r#"{"error":{"code":"usage_limit_reached","message":"Subscription allowance unavailable"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"type":"usage_limit_reached","message":"Subscription allowance unavailable"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"code":"usage_limit_reached","message":"Subscription allowance unavailable. Do not retry."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"type":"usage_limit_reached","message":"Subscription allowance unavailable. Do not retry."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Your daily usage limit is exhausted, please check if your plan can be upgraded."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Request not permitted because your daily usage limit is exhausted."}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Access denied: your daily usage limit (may include burst requests) has been reached"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"You have reached your 5-hour usage limit; resets in 5 minutes"}}"#,
                ),
                Resp::status(
                    403,
                    r#"{"error":{"message":"Your 5-hour usage limit has been reached, reset in 10 seconds"}}"#,
                ),
                Resp::status(
                    429,
                    r#"{"error":{"code":"usage_limit_reached","message":"Rate limit exceeded: 60 requests per minute"}}"#,
                )
                .header("retry-after", "0"),
                Resp::sse(fixture("openai-compat.sse")),
            ],
        );

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 }
                }
            }),
        )
        .await;

        for (idx, msg) in [
            "You do not have permission to view usage limits",
            "API key expired; rotate the key every 24 hours to avoid access limitations",
            "Permission denied: insufficient billing cycle permissions",
            "Usage limit resets in 5 hours; this endpoint is not available for your plan",
            "Your usage limit has not been reached; it resets in 5 hours",
            "Daily report generation failed because the deadline was exceeded. Check your usage limits.",
            "Access denied: your daily usage limit will be reached tomorrow",
            "Access denied: unless your daily usage limit is exhausted",
            "Access denied: if your daily usage limit is exhausted, and your monthly quota is depleted",
            "Access denied: your per-minute quota (not your daily quota) is exhausted",
            "Rate limit exceeded: per-minute limit (usage_limit_reached)",
            "Your usage limit has not been reached. (usage_limit_reached)",
            "Not sure whether your daily usage limit is reached. (usage_limit_reached)",
            "If your daily usage limit is exhausted: please wait. (usage_limit_reached)",
            "You've reached your daily usage limitation settings",
            "Your daily usage limit is exhausted? Contact support.",
            "Your daily usage limit is exhausted only if your plan is active",
            "If the following is true: your daily usage limit is exhausted, access may be denied.",
            "Your usage limit (per-second) has been reached (usage_limit_reached)",
            "Your daily usage limit (not) reached",
            "Subscription allowance unavailable (no code/type)",
            "Your usage limit has not been reached because your plan was renewed. (code)",
            "Your usage limit has not been reached because your plan was renewed. (type)",
            "If access is denied because your daily usage limit is exhausted, contact support.",
            "Your daily usage limit (if the report is accurate) has been reached (plain)",
            "Your daily usage limit (if the report is accurate) has been reached (code)",
            "Your daily usage limit (possibly) has been reached (plain)",
            "Your daily usage limit (possibly) has been reached (type)",
            "Your 5-minute usage limit has been reached (code)",
            "You've reached your 5-minute usage limit",
            "You've reached your 5-second usage limit",
        ]
        .into_iter()
        .enumerate()
        {
            let res = stream(&h, "compat/chat-model").await;
            assert_eq!(res["stop_reason"], "error", "case {idx} ({msg}): {res}");
            assert_eq!(
                res["error_kind"], "auth",
                "case {idx} ({msg}) must stay auth rather than quota: {res}"
            );
        }

        for (idx, msg) in [
            "code=usage_limit_reached with neutral Subscription allowance unavailable",
            "type=usage_limit_reached with neutral Subscription allowance unavailable",
            "code=usage_limit_reached with Subscription allowance unavailable. Do not retry.",
            "type=usage_limit_reached with Subscription allowance unavailable. Do not retry.",
            "exhausted with comma-separated advisory please check if upgrade",
            "causal because: Request not permitted because your daily usage limit is exhausted.",
            "403 daily usage limit with parenthetical modal (may include burst requests)",
            "5-hour usage limit with resets in 5 minutes countdown",
            "5-hour usage limit with reset in 10 seconds countdown",
        ]
        .into_iter()
        .enumerate()
        {
            let res = stream(&h, "compat/chat-model").await;
            assert_eq!(res["stop_reason"], "error", "quota case {idx} ({msg}): {res}");
            assert_eq!(
                res["error_kind"], "quota",
                "quota case {idx} ({msg}) must classify as quota: {res}"
            );
        }

        let retried = stream(&h, "compat/chat-model").await;
        assert_ne!(
            retried["stop_reason"], "error",
            "429 per-minute throttle with usage_limit_reached must retry as rate_limit: {retried}"
        );

        assert_eq!(server.count("/compat"), 42);
        h.shutdown().await;
    })
    .await
}
