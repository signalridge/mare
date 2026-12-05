use super::*;

/// HTTP errors extract and surface server request-id / trace-id headers.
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

        let m1 = stream(&h, "compat/chat-model").await;
        assert!(m1["error"].as_str().unwrap().contains("req-abc-123"), "x-request-id must appear in error: {m1}");

        let m2 = stream(&h, "compat/chat-model").await;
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

/// Minute rate limit 429 ("Token usage per minute exceeds the limit of 10000")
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
                "model": "compat/chat-model",
                "providers": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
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

/// OpenAI Responses route (HTTP and in-stream error paths) wires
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

/// Budget-adjusted reply_left retry must run `before_retry` (stopping on
/// persistence failure) and emit `llm/retry` with `reset = true` when partial output was streamed.
#[tokio::test]
async fn budget_adjusted_retry_runs_before_retry_and_emits_retry_reset() {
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
                // Case 1: before_retry fails -> no second call
                Resp::status(400, json!({"error": {"message": err_msg}}).to_string()),
                // Case 2: partial output then error -> before_retry succeeds, llm/retry emitted with reset=true
                Resp::sse(partial_then_err),
                Resp::sse(fixture("openai-compat.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        expose(&h);

        // Case 1: before_retry returns false -> must fail with kind="persist" and NOT make a 2nd request
        let m_persist: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            h.lua()
                .load(
                    r#"local m = LLM:resolve("compat/reasoner-model")
                    ON_ATTEMPT_CALLS = 0
                    return LLM:stream({
                        model = m,
                        messages = {{ role = "user", content = {{ { type = "text", text = "hi" } }} }},
                    }, nil, {
                        before_retry = function() ON_ATTEMPT_CALLS = ON_ATTEMPT_CALLS + 1 return false end,
                    })"#,
                )
                .call_async::<mlua::Value>(())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(m_persist["error_kind"], "persist", "before_retry failure must surface as persist: {m_persist}");
        assert_eq!(eval::<i64>(&h, "return ON_ATTEMPT_CALLS").await, 1);
        assert_eq!(server.count("/compat"), 1, "before_retry failure must prevent second provider call");

        // Case 2: partial output before error -> llm/retry emitted with reset = true
        let m_reset: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            h.lua()
                .load(
                    r#"local m = LLM:resolve("compat/reasoner-model")
                    RETRY_EVENTS = {}
                    ON_ATTEMPT_CALLS = 0
                    C.cordis:on("step/completed", function(ev) if ev.will_retry then table.insert(RETRY_EVENTS, ev) end end)
                    return LLM:stream({
                        model = m,
                        turn_id = "turn-1",
                        step_id = "step-1",
                        messages = {{ role = "user", content = {{ { type = "text", text = "hi" } }} }},
                    }, nil, {
                        before_retry = function() ON_ATTEMPT_CALLS = ON_ATTEMPT_CALLS + 1 return true end,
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
        let sensitive_sse = provider_fixture("anthropic/sensitive-stop.sse");
        server.route("/anthropic", vec![Resp::sse(sensitive_sse.clone()), Resp::sse(sensitive_sse)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 2 } } })).await;

        let m = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(m["error_kind"], "server", "must not map sensitive stop to retryable server: {m}");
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
        let sse = provider_fixture("openai-responses/failed-model-not-found.sse");
        server.route("/openai", vec![Resp::sse(sse.clone()), Resp::sse(sse)]);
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

/// table-driven error classification across every built-in provider, `errors.map` /
/// `errors.codes` overrides, generic fallback, and removal of `provider-openai` `M.classify` and
/// hardcoded vendor rules from `llm/errors.lua`.
#[tokio::test]
async fn provider_errors_classify_through_one_table() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENCODE_API_KEY", "test-opencode");
        let server = MockServer::start().await;

        struct Sample {
            model: &'static str,
            route: &'static str,
            resp: Resp,
            expect_kind: &'static str,
            expect_retried: bool,
        }

        let anthropic_ok = || Resp::sse(fixture("anthropic.sse"));
        let responses_ok = || Resp::sse(fixture("openai-responses.sse"));
        let google_ok = || Resp::sse(fixture("google.sse"));
        let compat_ok = || Resp::sse(fixture("openai-compat.sse"));

        let samples = vec![
            // Anthropic
            Sample {
                model: "anthropic/claude-sonnet-5-5",
                route: "/anthropic",
                resp: Resp::status(
                    429,
                    r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
                )
                .header("retry-after", "0"),
                expect_kind: "rate_limit",
                expect_retried: true,
            },
            Sample {
                model: "anthropic/claude-sonnet-5-5",
                route: "/anthropic",
                resp: Resp::status(
                    529,
                    r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                ),
                expect_kind: "overloaded",
                expect_retried: true,
            },
            Sample {
                model: "anthropic/claude-sonnet-5-5",
                route: "/anthropic",
                resp: Resp::status(
                    400,
                    r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}}"#,
                ),
                expect_kind: "context_overflow",
                expect_retried: false,
            },
            Sample {
                model: "anthropic/claude-sonnet-5-5",
                route: "/anthropic",
                resp: Resp::status(
                    400,
                    r#"{"type":"error","error":{"type":"invalid_request_error","message":"too many images"}}"#,
                ),
                expect_kind: "image_limit",
                expect_retried: false,
            },
            // OpenAI Responses
            Sample {
                model: "openai/gpt-6.1-terra",
                route: "/openai",
                resp: Resp::status(
                    429,
                    r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"Usage limit reached."}}"#,
                ),
                expect_kind: "quota",
                expect_retried: false,
            },
            Sample {
                model: "openai/gpt-6.1-terra",
                route: "/openai",
                resp: Resp::status(
                    429,
                    r#"{"error":{"type":"usage_limit_reached","plan_type":"plus","resets_at":1900000000,"message":"limit"}}"#,
                ),
                expect_kind: "usage_limit",
                expect_retried: false,
            },
            Sample {
                model: "openai/gpt-6.1-terra",
                route: "/openai",
                resp: Resp::status(503, r#"{"error":{"code":"server_is_overloaded","message":"overloaded"}}"#),
                expect_kind: "overloaded",
                expect_retried: true,
            },
            Sample {
                model: "openai/gpt-6.1-terra",
                route: "/openai",
                resp: Resp::sse(responses_event(json!({
                    "type": "response.failed",
                    "response": { "error": { "code": "model_not_found" } }
                }))),
                expect_kind: "model_not_found",
                expect_retried: false,
            },
            // Google
            Sample {
                model: "google/gemini-2.5-pro",
                route: "/google",
                resp: Resp::status(
                    429,
                    r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded per minute"}}]"#,
                )
                .header("retry-after", "0"),
                expect_kind: "rate_limit",
                expect_retried: true,
            },
            Sample {
                model: "google/gemini-2.5-pro",
                route: "/google",
                resp: Resp::status(
                    429,
                    r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"credit balance exhausted"}}]"#,
                ),
                expect_kind: "quota",
                expect_retried: false,
            },
            Sample {
                model: "google/gemini-2.5-pro",
                route: "/google",
                resp: Resp::sse(
                    "data: {\"error\":{\"code\":429,\"message\":\"Resource has been exhausted\",\"status\":\"RESOURCE_EXHAUSTED\"}}\n\n",
                ),
                expect_kind: "rate_limit",
                expect_retried: true,
            },
            // OpenAI Compat (DeepSeek + Cerebras)
            Sample {
                model: "compat/chat-model",
                route: "/compat",
                resp: Resp::status(
                    429,
                    r#"{"error":{"message":"请求过于频繁，超出TPM限制，请稍后重试"}}"#,
                )
                .header("retry-after", "0"),
                expect_kind: "rate_limit",
                expect_retried: true,
            },
            Sample {
                model: "compat/chat-model",
                route: "/compat",
                resp: Resp::status(429, r#"{"error":{"message":"账户余额不足，请充值后重试"}}"#),
                expect_kind: "quota",
                expect_retried: false,
            },
            Sample {
                model: "compat/chat-model",
                route: "/compat",
                resp: Resp::status(400, r#"{"error":{"message":"Prompt too long"}}"#),
                expect_kind: "context_overflow",
                expect_retried: false,
            },
            Sample {
                model: "cerebras/llama-3.3-70b",
                route: "/cerebras",
                resp: Resp::status(400, ""),
                expect_kind: "context_overflow",
                expect_retried: false,
            },
            Sample {
                model: "cerebras/llama-3.3-70b",
                route: "/cerebras",
                resp: Resp::status(400, "400 status code (no body)"),
                expect_kind: "context_overflow",
                expect_retried: false,
            },
            // opencode Go (both routes)
            Sample {
                model: "opencode-go/glm-5.3-flash",
                route: "/gw/anthropic",
                resp: Resp::status(400, r#"{"type":"error","error":{"type":"invalid_request_error","message":"MissingSessionID"}}"#),
                expect_kind: "invalid",
                expect_retried: false,
            },
            Sample {
                model: "opencode-go/crouton-alpha-free",
                route: "/gw/openai",
                resp: Resp::status(429, r#"{"error":{"code":"goUsageLimitError","message":"limit reached"}}"#),
                expect_kind: "quota",
                expect_retried: false,
            },
            Sample {
                model: "opencode-go/crouton-alpha-free",
                route: "/gw/openai",
                resp: Resp::status(429, r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"limit reached"}}"#),
                expect_kind: "quota",
                expect_retried: false,
            },
        ];

        let mut routes: std::collections::BTreeMap<&str, Vec<Resp>> = std::collections::BTreeMap::new();
        for s in &samples {
            let q = routes.entry(s.route).or_default();
            q.push(s.resp.clone());
            if s.expect_retried {
                q.push(match s.route {
                    "/anthropic" | "/gw/anthropic" => anthropic_ok(),
                    "/openai" | "/gw/openai" => responses_ok(),
                    "/google" => google_ok(),
                    _ => compat_ok(),
                });
            }
        }
        // Extra routes for `errors.map` / `errors.codes` overrides and generic fallback.
        routes.insert(
            "/custom-map",
            vec![
                Resp::status(400, r#"{"error":{"code":"soft_throttle","message":"slow"}}"#),
                compat_ok(),
                Resp::status(503, r#"{"error":{"code":"bad_tenant","message":"blocked"}}"#),
                Resp::status(429, r#"{"error":{"code":"goUsageLimitError","message":"generic limit"}}"#).header("retry-after", "0"),
                compat_ok(),
                Resp::status(418, r#"{"error":{"message":"plain teapot"}}"#),
            ],
        );
        for (path, resps) in routes {
            server.route(path, resps);
        }

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "cerebras": {
                        "base_url": format!("{}/cerebras", server.base),
                        "dialect": "cerebras",
                        "no_key": true,
                        "models": [{ "model_id": "llama-3.3-70b" }]
                    },
                    "custom-ep": {
                        "base_url": format!("{}/custom-map", server.base),
                        "no_key": true,
                        "models": [{ "model_id": "m1" }]
                    }
                },
                "plugins": {
                    "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 },
                    "provider-opencode-go": {
                        "base_url": format!("{}/gw", server.base),
                        "routes": { "responses": { "path": "/openai" }, "anthropic": { "path": "/anthropic" } },
                        "model_routes": { "glm-*": "anthropic" }
                    }
                }
            }),
        )
        .await;

        let mut expected_counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for (idx, s) in samples.iter().enumerate() {
            let msg = stream(&h, s.model).await;
            let inc = if s.expect_retried { 2 } else { 1 };
            *expected_counts.entry(s.route).or_insert(0) += inc;
            assert_eq!(server.count(s.route), expected_counts[s.route], "sample {idx} ({}): {msg}", s.model);
            if s.expect_retried {
                assert_ne!(msg["stop_reason"], "error", "sample {idx} ({}) should recover on retry: {msg}", s.model);
            } else {
                assert_eq!(msg["stop_reason"], "error", "sample {idx} ({}): {msg}", s.model);
                assert_eq!(msg["error_kind"], s.expect_kind, "sample {idx} ({}): {msg}", s.model);
            }
        }

        // Verify provider.errors.map / provider.errors.codes override generic rules, generic fallback
        // handles unknown errors without vendor words in llm/errors.lua, and RESPONSES.classify is gone.
        let (has_legacy_classify, k1, k2, k3, k4): (bool, String, String, String, String) = eval(
            &h,
            r#"
          local RESPONSES = require("provider-openai.wire")
          local has_legacy = RESPONSES.classify ~= nil
          local p = LLM:provider("custom-ep")
          p.errors = {
            codes = { bad_tenant = { kind = "invalid", retryable = false } },
            map = function(raw)
              if raw.api_code == "soft_throttle" then
                return { kind = "rate_limit", retryable = true, hint = "mapped" }
              end
            end,
          }
          local r1 = LLM:stream({ model = LLM:resolve("custom-ep/m1"), messages = {}, no_fallback = true }, function() end)
          local r2 = LLM:stream({ model = LLM:resolve("custom-ep/m1"), messages = {}, no_fallback = true }, function() end)
          -- Remove vendor override and verify unknown provider no longer hits opencode-go's vendor word
          -- in llm/errors.lua (429 falls back to generic rate_limit and retries, 418 falls back to invalid).
          p.errors = nil
          local r3 = LLM:stream({ model = LLM:resolve("custom-ep/m1"), messages = {}, no_fallback = true }, function() end)
          local r4 = LLM:stream({ model = LLM:resolve("custom-ep/m1"), messages = {}, no_fallback = true }, function() end)
          return has_legacy, tostring(r1.stop_reason), tostring(r2.error_kind), tostring(r3.stop_reason), tostring(r4.error_kind)
        "#,
        )
        .await;
        assert!(!has_legacy_classify, "provider-openai wire.M.classify must be deleted");
        assert_eq!(k1, "tool_use", "errors.map retryable=true override must retry 400 and recover");
        assert_eq!(k2, "invalid", "errors.codes must override 503 to non-retryable invalid");
        assert_eq!(k3, "tool_use", "removed vendor code on unrelated provider must fall back to generic 429 rate_limit");
        assert_eq!(k4, "invalid", "unknown 4xx error must fall back to generic invalid");
        assert_eq!(server.count("/custom-map"), 6);

        h.shutdown().await;
    })
    .await
}

/// OpenAI 429 `slow_down` arriving inside a `response.failed` SSE event has no HTTP status and
/// carries `"Request rate increased too quickly."`: it must classify as retryable `rate_limit`,
/// while billing/quota phrases (`LIMIT_WORDS`) still take precedence over it.
#[tokio::test]
async fn request_rate_increased_too_quickly_retries_unless_quota_limit() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let slow_down_sse = responses_event(json!({
            "type": "response.failed",
            "response": { "error": { "code": "slow_down", "message": "Request rate increased too quickly. Please slow down." } }
        }));
        let quota_and_slow_down_sse = responses_event(json!({
            "type": "response.failed",
            "response": { "error": { "message": "You exceeded your current quota; request rate increased too quickly." } }
        }));
        server.route(
            "/openai",
            vec![
                Resp::sse(slow_down_sse),
                Resp::sse(fixture("openai-responses.sse")),
                Resp::sse(quota_and_slow_down_sse),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } } }),
        )
        .await;

        let ok_after_retry = stream(&h, "openai/gpt-6.1-terra").await;
        assert_ne!(
            ok_after_retry["stop_reason"], "error",
            "in-stream 'request rate increased too quickly' must retry as rate_limit: {ok_after_retry}"
        );
        assert_eq!(server.count("/openai"), 2, "must retry once and succeed");

        let quota_err = stream(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(quota_err["stop_reason"], "error", "{quota_err}");
        assert_eq!(quota_err["error_kind"], "quota", "LIMIT_WORDS must still beat RETRY_WORDS: {quota_err}");
        assert_eq!(server.count("/openai"), 3, "quota error must not retry");

        h.shutdown().await;
    })
    .await
}

/// Issue #92: generic body error class labels (`api_error`, `server_error`,
/// `invalid_request_error`, `authentication_error`) must never override an HTTP 4xx/5xx error
/// status, while specific condition codes (`rate_limit_error`, `insufficient_quota`,
/// `x-should-retry`) keep deciding at any status and HTTP 200 in-stream errors still use the body
/// label.
#[tokio::test]
async fn generic_body_error_type_never_overrides_http_status_but_decides_in_stream() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let anthropic_ok = || Resp::sse(fixture("anthropic.sse"));
        let responses_ok = || Resp::sse(fixture("openai-responses.sse"));

        server.route(
            "/anthropic",
            vec![
                // 1) HTTP 400 + api_error -> fatal invalid, NOT retried
                Resp::status(
                    400,
                    json!({"type": "error", "error": {"type": "api_error", "message": "bad param"}}).to_string(),
                ),
                // 2) HTTP 400 + authentication_error -> invalid (400), NOT auth
                Resp::status(
                    400,
                    json!({"type": "error", "error": {"type": "authentication_error", "message": "bad param"}})
                        .to_string(),
                ),
                // 3) HTTP 401 + api_error -> auth (401), NOT retried
                Resp::status(
                    401,
                    json!({"type": "error", "error": {"type": "api_error", "message": "unauthorized"}}).to_string(),
                ),
                // 4) HTTP 503 + invalid_request_error -> retried as server and recovers
                Resp::status(
                    503,
                    json!({"type": "error", "error": {"type": "invalid_request_error", "message": "upstream down"}})
                        .to_string(),
                ),
                anthropic_ok(),
                // 5) HTTP 503 + authentication_error -> retried as server and recovers
                Resp::status(
                    503,
                    json!({"type": "error", "error": {"type": "authentication_error", "message": "proxy 503"}})
                        .to_string(),
                ),
                anthropic_ok(),
                // 6) Specific condition code: HTTP 400 + rate_limit_error -> retried as rate_limit
                Resp::status(
                    400,
                    json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}}).to_string(),
                )
                .header("retry-after", "0"),
                anthropic_ok(),
                // 7) Explicit header: HTTP 400 + api_error + x-should-retry: true -> retried
                Resp::status(
                    400,
                    json!({"type": "error", "error": {"type": "api_error", "message": "retry me"}}).to_string(),
                )
                .header("x-should-retry", "true"),
                anthropic_ok(),
                // 8) Mid-stream HTTP 200 + api_error -> body label decides: retried as server
                Resp::sse(
                    "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"mid-stream fail\"}}\n\n",
                ),
                anthropic_ok(),
                // 9) Mid-stream HTTP 200 + invalid_request_error -> body label decides: fatal invalid
                Resp::sse(
                    "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"bad stream arg\"}}\n\n",
                ),
                // 10) Mid-stream HTTP 200 + authentication_error -> body label decides: fatal auth
                Resp::sse(
                    "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"expired token\"}}\n\n",
                ),
            ],
        );

        server.route(
            "/openai",
            vec![
                // 11) OpenAI HTTP 400 + server_error -> fatal invalid, NOT retried
                Resp::status(
                    400,
                    json!({"error": {"type": "server_error", "code": "server_error", "message": "bad param"}})
                        .to_string(),
                ),
                // 12) OpenAI HTTP 503 + insufficient_quota (specific condition) -> fatal quota, NOT retried
                Resp::status(
                    503,
                    json!({"error": {"code": "insufficient_quota", "message": "no credits"}}).to_string(),
                ),
                // 13) OpenAI mid-stream HTTP 200 + server_error -> body label decides: retried as server
                Resp::sse(responses_event(json!({
                    "type": "response.failed",
                    "response": { "error": { "code": "server_error", "message": "mid-stream backend fail" } }
                }))),
                responses_ok(),
            ],
        );

        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } } }),
        )
        .await;

        let a1 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!((a1["stop_reason"].as_str(), a1["error_kind"].as_str()), (Some("error"), Some("invalid")), "400 + api_error must be fatal invalid: {a1}");

        let a2 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!((a2["stop_reason"].as_str(), a2["error_kind"].as_str()), (Some("error"), Some("invalid")), "400 + authentication_error must be invalid: {a2}");

        let a3 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!((a3["stop_reason"].as_str(), a3["error_kind"].as_str()), (Some("error"), Some("auth")), "401 + api_error must be auth: {a3}");

        let a4 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(a4["stop_reason"], "error", "503 + invalid_request_error must retry and recover: {a4}");

        let a5 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(a5["stop_reason"], "error", "503 + authentication_error must retry and recover: {a5}");

        let a6 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(a6["stop_reason"], "error", "400 + rate_limit_error (specific condition) must retry: {a6}");

        let a7 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(a7["stop_reason"], "error", "400 + api_error + x-should-retry: true must retry: {a7}");

        let a8 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(a8["stop_reason"], "error", "HTTP 200 mid-stream api_error must retry: {a8}");

        let a9 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!((a9["stop_reason"].as_str(), a9["error_kind"].as_str()), (Some("error"), Some("invalid")), "HTTP 200 mid-stream invalid_request_error must be invalid: {a9}");

        let a10 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!((a10["stop_reason"].as_str(), a10["error_kind"].as_str()), (Some("error"), Some("auth")), "HTTP 200 mid-stream authentication_error must be auth: {a10}");

        // 5 fatal (1 each) + 5 retried (2 each) = 15 Anthropic requests.
        assert_eq!(server.count("/anthropic"), 15, "unexpected Anthropic retry count");

        let o1 = stream(&h, "openai/gpt-6.1-terra").await;
        assert_eq!((o1["stop_reason"].as_str(), o1["error_kind"].as_str()), (Some("error"), Some("invalid")), "OpenAI 400 + server_error must be fatal invalid: {o1}");

        let o2 = stream(&h, "openai/gpt-6.1-terra").await;
        assert_eq!((o2["stop_reason"].as_str(), o2["error_kind"].as_str()), (Some("error"), Some("quota")), "OpenAI 503 + insufficient_quota must be fatal quota: {o2}");

        let o3 = stream(&h, "openai/gpt-6.1-terra").await;
        assert_ne!(o3["stop_reason"], "error", "OpenAI HTTP 200 mid-stream server_error must retry: {o3}");

        // 2 fatal (1 each) + 1 retried (2) = 4 OpenAI requests.
        assert_eq!(server.count("/openai"), 4, "unexpected OpenAI retry count");

        // 14) Custom wire declaring `generic = true` on its own class label (`bad_request`) gets
        // identical HTTP-status precedence: 503 retries as server, HTTP 200 mid-stream stays invalid,
        // while a non-generic custom code (`specific_invalid`) overrides HTTP 503 as fatal invalid.
        let (k503_gen, r503_gen, k200_gen, r200_gen, k503_spec, r503_spec): (String, bool, String, bool, String, bool) =
            eval(
                &h,
                r#"
                local custom_codes = {
                    bad_request = { kind = "invalid", generic = true },
                    specific_invalid = { kind = "invalid" },
                }
                local e1 = LLM:http_error(
                    "CustomWire",
                    { status = 503, headers = {}, text = function() return '{"error":{"code":"bad_request","message":"upstream down"}}' end },
                    { codes = custom_codes }
                )
                local k1, r1 = LLM:classify(e1)
                local e2 = LLM:stream_error(
                    "CustomWire",
                    { code = "bad_request", message = "bad stream arg" },
                    { codes = custom_codes }
                )
                local k2, r2 = LLM:classify(e2)
                local e3 = LLM:http_error(
                    "CustomWire",
                    { status = 503, headers = {}, text = function() return '{"error":{"code":"specific_invalid","message":"hard schema error"}}' end },
                    { codes = custom_codes }
                )
                local k3, r3 = LLM:classify(e3)
                return k1, r1, k2, r2, k3, r3
                "#,
            )
            .await;
        assert_eq!((k503_gen.as_str(), r503_gen), ("server", true), "custom generic code must yield to HTTP 503");
        assert_eq!((k200_gen.as_str(), r200_gen), ("invalid", false), "custom generic code must decide on HTTP 200");
        assert_eq!((k503_spec.as_str(), r503_spec), ("invalid", false), "non-generic custom code must still override HTTP 503");

        h.shutdown().await;
    })
    .await
}

/// #272 (1): Digits inside `request_id` (e.g. `req-500-abc`) appended to diagnostics must not
/// trigger retry status-word classification on an otherwise non-retryable stream error.
#[tokio::test]
async fn repro_272_request_id_digits_must_not_trigger_retry_classification() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sse = "data: {\"error\":{\"message\":\"custom upstream rejection without status\",\"request_id\":\"req-500-abc\"}}\n\n";
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route("/compat", vec![Resp::sse(sse), Resp::sse(ok_sse)]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } } }),
        )
        .await;

        let msg = stream(&h, "compat/chat-model").await;
        assert_eq!(
            server.count("/compat"),
            1,
            "digits '500' inside request_id must not cause a non-retryable stream error to be retried: {msg}"
        );
        assert_eq!(msg["stop_reason"], "error", "{msg}");
        assert_ne!(msg["error_kind"], "server", "{msg}");
        assert!(
            msg["error"].as_str().is_some_and(|e| e.contains("[request-id: req-500-abc]")),
            "request_id diagnostic must still be preserved: {msg}"
        );
        h.shutdown().await;
    })
    .await
}

/// #272 (2): Unstructured transient disconnect messages (`"terminated: ECONNRESET"`) must retry.
#[tokio::test]
async fn repro_272_unstructured_transient_disconnect_message_retries() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sse = "data: {\"error\":{\"message\":\"terminated: ECONNRESET\"}}\n\n";
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route("/compat", vec![Resp::sse(sse), Resp::sse(ok_sse)]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } } }),
        )
        .await;

        let msg = stream(&h, "compat/chat-model").await;
        assert_ne!(
            msg["stop_reason"], "error",
            "unstructured transient disconnect ('terminated: ECONNRESET') should retry: {msg}"
        );
        assert_eq!(server.count("/compat"), 2, "{msg}");
        h.shutdown().await;
    })
    .await
}

/// #272 (3): Verified gateway mid-stream disconnect phrases retry, while status-like digits in
/// inline IDs/byte counts and non-transient `"account terminated"` messages do not retry.
#[tokio::test]
async fn repro_272_gateway_mid_stream_disconnects_and_inline_id_negatives() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);

        let retryable_messages = [
            "stream disconnected before completion: stream closed before response.completed",
            "The provider ended the response before it was complete.",
            "The connection to the provider was reset.",
            "The provider reported a failure while generating the response.",
        ];
        let non_retryable_messages = [
            "upstream failure (request_id=req_011CU503xyz)",
            "image exceeds 5 MB maximum: 5316784 bytes > 5242880 bytes",
            "account terminated",
        ];

        let mut responses = Vec::new();
        for msg in retryable_messages {
            responses.push(Resp::sse(format!("data: {}\n\n", json!({ "error": { "message": msg } }))));
            responses.push(Resp::sse(ok_sse.clone()));
        }
        for msg in non_retryable_messages {
            responses.push(Resp::sse(format!("data: {}\n\n", json!({ "error": { "message": msg } }))));
        }
        server.route("/compat", responses);

        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } } }),
        )
        .await;

        for expected in retryable_messages {
            let res = stream(&h, "compat/chat-model").await;
            assert_ne!(
                res["stop_reason"], "error",
                "verified transient disconnect ({expected}) must retry and succeed: {res}"
            );
        }
        for expected in non_retryable_messages {
            let res = stream(&h, "compat/chat-model").await;
            assert_eq!(res["stop_reason"], "error", "non-retryable stream error ({expected}) must not retry: {res}");
        }
        let expected_calls = retryable_messages.len() * 2 + non_retryable_messages.len();
        assert_eq!(server.count("/compat"), expected_calls);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_324_openai_responses_cyber_policy_classified_as_refusal() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let http_400 = json!({
            "error": {
                "message": "Your request was blocked by cyber safety policy.",
                "type": "invalid_request_error",
                "code": "cyber_policy"
            }
        });
        let sse_failed = responses_event(json!({
            "type": "response.failed",
            "response": {
                "error": {
                    "code": "cyber_policy",
                    "message": "Your request was blocked by cyber safety policy."
                }
            }
        }));
        server.route(
            "/openai",
            vec![
                Resp::status(400, http_400.to_string()),
                Resp::sse(sse_failed.clone()),
                Resp::status(400, http_400.to_string()),
                Resp::sse(sse_failed),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": { "llm": { "retries": 2, "retry_base_ms": 1, "retry_max_ms": 2 } },
                "providers": {
                    "custom-resp": {
                        "wire": "openai-responses",
                        "base_url": format!("{}/openai", server.base),
                        "api_key": "test-key",
                        "models": [{ "model_id": "gpt-6.1-terra", "context_window": 128000, "max_output": 4096 }]
                    }
                }
            }),
        )
        .await;

        for model in ["openai/gpt-6.1-terra", "custom-resp/gpt-6.1-terra"] {
            let http_msg = stream(&h, model).await;
            assert_eq!(http_msg["stop_reason"], "error", "{model} HTTP: {http_msg}");
            assert_eq!(http_msg["error_kind"], "refusal", "{model} HTTP cyber_policy must map to refusal: {http_msg}");
            assert_eq!(http_msg["error_code"], "llm.refusal", "{model} HTTP: {http_msg}");
            assert_eq!(http_msg["error_data"]["raw_code"], "cyber_policy", "{model} HTTP: {http_msg}");

            let sse_msg = stream(&h, model).await;
            assert_eq!(sse_msg["stop_reason"], "error", "{model} SSE: {sse_msg}");
            assert_eq!(sse_msg["error_kind"], "refusal", "{model} SSE cyber_policy must map to refusal: {sse_msg}");
            assert_eq!(sse_msg["error_code"], "llm.refusal", "{model} SSE: {sse_msg}");
            assert_eq!(sse_msg["error_data"]["raw_code"], "cyber_policy", "{model} SSE: {sse_msg}");
        }
        assert_eq!(server.count("/openai"), 4, "cyber_policy refusal must be terminal (no retries)");
        h.shutdown().await;
    })
    .await
}

/// #753 A-P1-19: `llm.http_error` passes `{ max_bytes = 16384 }` to `resp:text(...)`, bounds
/// `body`/`raw_message`/`message` at 16,384 bytes even when mocked `text()` ignores opts, flags
/// `body_truncated`/`json_truncated`, and preserves HTTP status vs non-4xx/5xx `malformed_response`.
#[tokio::test]
async fn http_error_bounds_oversize_error_bodies_and_classifies_truncated_json() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let padding = "x".repeat(20_000);
        let huge_json = format!(r#"{{"error":{{"message":"overflow_detail_{padding}"}}}}"#);
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route("/compat", vec![Resp::status(502, huge_json), Resp::sse(ok_sse)]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } } }),
        )
        .await;

        let wire_msg = stream(&h, "compat/chat-model").await;
        assert_eq!(
            wire_msg["stop_reason"], "stop",
            "HTTP 502 with >16KiB truncated JSON must still retry as server: {wire_msg}"
        );
        assert_eq!(server.count("/compat"), 2);

        let report_json: String = eval(
            &h,
            r#"
            local seen_opts
            local big = '{"error":{"message":"' .. string.rep("z", 20000) .. '"}}'
            local resp502 = {
                status = 502,
                headers = {},
                text = function(_, opts)
                    seen_opts = opts
                    return big:sub(1, opts.max_bytes), true
                end,
            }
            local e502 = LLM:http_error("OpenAI", resp502)

            local resp200 = {
                status = 200,
                headers = {},
                text = function(_, opts)
                    return big:sub(1, opts.max_bytes), true
                end,
            }
            local e200 = LLM:http_error("OpenAI", resp200)

            -- Legacy/mock resp:text() ignoring opts and returning >16384 bytes still gets capped cleanly.
            local mock_err = LLM:http_error("Anthropic", {
                status = 400,
                headers = { ["request-id"] = "req-long-1" },
                text = function() return big end,
            })

            return mare.json.encode({
                max_bytes = seen_opts and seen_opts.max_bytes,
                e502 = {
                    kind = e502.kind,
                    retryable = e502.retryable,
                    body_len = #e502.body,
                    raw_len = #e502.raw_message,
                    msg_len = #e502.message,
                    body_truncated = e502.body_truncated,
                    json_truncated = e502.json_truncated,
                    data_body_truncated = e502.data and e502.data.body_truncated,
                    data_json_truncated = e502.data and e502.data.json_truncated,
                },
                e200 = {
                    kind = e200.kind,
                    retryable = e200.retryable,
                    json_truncated = e200.json_truncated,
                },
                mock = {
                    kind = mock_err.kind,
                    body_len = #mock_err.body,
                    raw_len = #mock_err.raw_message,
                    msg_len = #mock_err.message,
                    body_truncated = mock_err.body_truncated,
                    json_truncated = mock_err.json_truncated,
                },
            })
            "#,
        )
        .await;
        let report: Value = serde_json::from_str(&report_json).unwrap();
        assert_eq!(report["max_bytes"], 16384, "{report}");
        assert_eq!(report["e502"]["kind"], "server", "{report}");
        assert_eq!(report["e502"]["retryable"], true, "{report}");
        assert_eq!(report["e502"]["body_truncated"], true, "{report}");
        assert_eq!(report["e502"]["json_truncated"], true, "{report}");
        assert_eq!(report["e502"]["data_body_truncated"], true, "{report}");
        assert_eq!(report["e502"]["data_json_truncated"], true, "{report}");
        assert!(report["e502"]["body_len"].as_u64().unwrap() <= 16384, "{report}");
        assert!(report["e502"]["raw_len"].as_u64().unwrap() <= 16384, "{report}");
        assert!(report["e502"]["msg_len"].as_u64().unwrap() <= 16384, "{report}");

        assert_eq!(report["e200"]["kind"], "malformed_response", "{report}");
        assert_eq!(report["e200"]["retryable"], false, "{report}");
        assert_eq!(report["e200"]["json_truncated"], true, "{report}");

        assert_eq!(report["mock"]["kind"], "invalid", "{report}");
        assert_eq!(report["mock"]["body_truncated"], true, "{report}");
        assert_eq!(report["mock"]["json_truncated"], true, "{report}");
        assert!(report["mock"]["body_len"].as_u64().unwrap() <= 16384, "{report}");
        assert!(report["mock"]["raw_len"].as_u64().unwrap() <= 16384, "{report}");
        assert!(report["mock"]["msg_len"].as_u64().unwrap() <= 16384, "{report}");

        h.shutdown().await;
    })
    .await
}
