//! Retry policy: Retry-After, backoff, idle timeouts, cancellation and what is never retried.

use super::*;

#[tokio::test]
async fn rate_limit_is_retried_after_retry_after() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let err = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        server.route(
            "/anthropic",
            vec![Resp::status(429, err).header("retry-after", "0"), Resp::sse(fixture("anthropic.sse"))],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_fixture_message("anthropic", &msg, 5);
        assert_eq!(server.count("/anthropic"), 2);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn server_retry_delay_over_the_limit_fails_without_retrying() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        // the server asks for 100s; clamping to the cap would only hit the limit again:
        // fail at once and say why
        server.route(
            "/google",
            vec![Resp::status(503, "{}").header("retry-after", "100"), Resp::sse(fixture("google.sse"))],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "google/gemini-2.5-pro").await;
        assert_eq!(msg["stop_reason"], "error", "{msg}");
        assert!(msg["error"].as_str().unwrap().contains("asked to wait 100s"), "{msg}");
        assert_eq!(server.count("/google"), 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn stream_cut_mid_message_is_retried_without_duplicating_text() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let full = fixture("openai-responses.sse");
        let cut = full.find("it now.").unwrap() + 40; // after the text, before the tool call
        server.route("/openai", vec![Resp::sse(full.clone()).cut(cut), Resp::sse(full)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "openai/gpt-6.1-terra").await;
        assert_fixture_message("openai", &msg, 0);
        let texts = msg["content"].as_array().unwrap().iter().filter(|b| b["type"] == "text").count();
        assert_eq!(texts, 1, "half-streamed text must not be committed twice: {msg}");
        assert_eq!(server.count("/openai"), 2);
        h.shutdown().await;
    })
    .await
}

// ---- provider and streaming boundary cases ---------------------------------

/// A shortened copy of a fixture without its final event block(s) matching `drop`.
fn without(fixture_name: &str, drop: &str) -> String {
    fixture(fixture_name).split("\n\n").filter(|b| !b.contains(drop)).collect::<Vec<_>>().join("\n\n")
}

#[tokio::test]
async fn streams_without_their_end_signal_are_retried() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        // Anthropic needs message_stop, compat a non-empty finish_reason ([DONE] alone isn't one),
        // Google a finishReason; anything less is a cut stream
        server.route(
            "/anthropic",
            vec![Resp::sse(without("anthropic.sse", "message_stop")), Resp::sse(fixture("anthropic.sse"))],
        );
        server.route(
            "/compat",
            vec![
                Resp::sse(without("openai-compat.sse", "finish_reason\":\"tool_calls")),
                Resp::sse(fixture("openai-compat.sse")),
            ],
        );
        let google_cut = fixture("google.sse").replace(",\"finishReason\":\"STOP\"", "");
        server.route("/google", vec![Resp::sse(google_cut), Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        for (model, prefix, cw) in [
            ("anthropic/claude-sonnet-5-5", "/anthropic", 5),
            ("compat/reasoner-model", "/compat", 0),
            ("google/gemini-2.5-pro", "/google", 0),
        ] {
            let msg = stream(&h, model).await;
            assert_fixture_message(model, &msg, cw);
            assert_eq!(server.count(prefix), 2, "{model}");
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn an_idle_stream_times_out_and_is_retried() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/anthropic",
            vec![Resp::sse(fixture("anthropic.sse")).stall(60, 5000), Resp::sse(fixture("anthropic.sse"))],
        );
        let h =
            provider_host(&mut env, &server, json!({ "plugins": { "llm": { "stream_idle_timeout_ms": 300 } } })).await;
        let t0 = std::time::Instant::now();
        let msg = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_fixture_message("anthropic", &msg, 5);
        assert_eq!(server.count("/anthropic"), 2);
        assert!(t0.elapsed() < std::time::Duration::from_secs(4), "the idle watchdog didn't fire: {:?}", t0.elapsed());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelling_a_stalled_stream_is_never_retried() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic.sse")).stall(60, 5000)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        // cancel once the server has the request (not after a fixed delay: on a loaded machine
        // the request may not even have gone out yet, and then nothing was cancelled mid-stream)
        let seen = server.counter("/anthropic");
        let seen = mare_shared::lua::reg::test_sync_fn(h.lua(), move |_, ()| Ok(seen())).unwrap();
        h.lua().globals().set("SEEN", seen).unwrap();
        let v: mlua::Value = h
            .lua()
            .load(r#"
local m = assert(LLM:resolve("anthropic/claude-sonnet-5-5"))
local tok = mare.task.token()
mare.task.spawn(function()
  while SEEN() < 1 do mare.task.sleep(10) end
  mare.task.sleep(100)
  tok:cancel()
end)
return LLM:stream({ model = m, cancel = tok, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
"#)
            .eval_async()
            .await
            .unwrap();
        let msg = mare_shared::lua::lua_to_json(h.lua(), v).unwrap();
        assert_eq!(msg["stop_reason"], "aborted", "{msg}");
        assert_eq!(server.count("/anthropic"), 1, "a user cancel is never wrapped or retried");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn retry_after_ms_is_honored() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let err = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        server.route(
            "/anthropic",
            vec![Resp::status(429, err).header("retry-after-ms", "30"), Resp::sse(fixture("anthropic.sse"))],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retry_base_ms": 30000 } } })).await;
        let t0 = std::time::Instant::now();
        let msg = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_fixture_message("anthropic", &msg, 5);
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "retry-after-ms not used: {:?}", t0.elapsed());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn x_should_retry_overrides_the_status() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let bad = r#"{"error":{"message":"try later"}}"#;
        server.route(
            "/compat",
            vec![Resp::status(400, bad).header("x-should-retry", "true"), Resp::sse(fixture("openai-compat.sse"))],
        );
        server.route("/google", vec![Resp::status(503, "{}").header("x-should-retry", "false")]);
        let h = provider_host(&mut env, &server, json!({})).await;
        assert_fixture_message("compat", &stream(&h, "compat/reasoner-model").await, 0);
        assert_eq!(server.count("/compat"), 2, "400 + x-should-retry: true is retried");
        let msg = stream(&h, "google/gemini-2.5-pro").await;
        assert_eq!(msg["stop_reason"], "error", "{msg}");
        assert_eq!(server.count("/google"), 1, "503 + x-should-retry: false is not");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn exhausted_quota_is_not_retried_but_a_per_minute_limit_is() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let quota = r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota, check your plan and billing details"}}"#;
        server.route("/compat", vec![Resp::status(429, quota)]);
        let per_minute = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded for metric generate_content_requests per minute"}}]"#;
        server.route("/google", vec![Resp::status(429, per_minute), Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "compat/reasoner-model").await;
        assert_eq!(msg["error_kind"], "quota", "{msg}");
        assert_eq!(server.count("/compat"), 1);
        assert_fixture_message("google", &stream(&h, "google/gemini-2.5-pro").await, 0);
        assert_eq!(server.count("/google"), 2, "a per-minute quota is a rate limit");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn overloaded_is_retried_but_only_a_few_times() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let err = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        server.route("/anthropic", vec![Resp::status(529, err)]);
        // overloaded has its own, smaller budget than the general `retries`
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retries": 5, "overloaded_retries": 1 } } }),
        )
        .await;
        let msg = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(msg["error_kind"], "overloaded", "{msg}");
        assert_eq!(server.count("/anthropic"), 2, "1 + overloaded_retries (1), not 1 + retries");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn an_empty_answer_is_retried_unless_it_was_filtered() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let empty = compat_events(&[json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})]);
        let filtered = compat_events(&[json!({"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]})]);
        server.route("/compat", vec![Resp::sse(empty), Resp::sse(fixture("openai-compat.sse")), Resp::sse(filtered)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        assert_fixture_message("compat", &stream(&h, "compat/reasoner-model").await, 0);
        assert_eq!(server.count("/compat"), 2, "an empty answer is retried");
        let msg = stream(&h, "compat/reasoner-model").await;
        assert_eq!(msg["stop_reason"], "filtered", "{msg}");
        assert_eq!(server.count("/compat"), 3, "a filtered empty answer is not retried");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn backoff_jitter_is_within_ten_percent() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/google", vec![Resp::status(500, "{}"), Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retry_base_ms": 100 } } })).await;
        exec(&h, r#"DELAYS = {}; mare.on("step/completed", function(e) if e.will_retry then DELAYS[#DELAYS + 1] = e.delay_ms end end)"#).await;
        assert_fixture_message("google", &stream(&h, "google/gemini-2.5-pro").await, 0);
        let d: f64 = eval(&h, "return DELAYS[1]").await;
        assert!((90.0..=110.0).contains(&d), "symmetric ±10% around 100ms: {d}");
        h.shutdown().await;
    })
    .await
}

/// An error response whose body can't be read (connection reset mid-body) is a retryable
/// transport failure, even for a status that would otherwise be final.
#[tokio::test]
async fn a_failed_error_body_read_is_retried() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let cut = Resp::status(400, r#"{"error":{"message":"bad"#).header("content-length", "1000").cut(10);
        server.route("/compat", vec![cut, Resp::sse(fixture("openai-compat.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        assert_fixture_message("compat", &stream(&h, "compat/reasoner-model").await, 0);
        assert_eq!(server.count("/compat"), 2);
        h.shutdown().await;
    })
    .await
}

/// Retryable status codes found in error text match as whole words only: not
/// inside a request id, a byte count or a longer number.
#[tokio::test]
async fn retryable_status_codes_in_messages_match_whole_words() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(&mut env, &server, json!({})).await;
        let cases: Vec<(String, bool)> = eval::<mlua::Table>(
            &h,
            r#"
local out = {}
for _, m in ipairs({
  "upstream answered 408 Request Timeout", "HTTP 409: conflict, try again", "(409)",
  "request id req_4089abc failed", "wrote 14080 bytes", "error 5290 in module", "code=4091",
}) do
  local _, retry = LLM:classify({ message = m })
  out[#out + 1] = { m, retry }
end
return out"#,
        )
        .await
        .sequence_values::<mlua::Table>()
        .map(|t| {
            let t = t.unwrap();
            (t.get(1).unwrap(), t.get(2).unwrap())
        })
        .collect();
        let retried: Vec<&str> = cases.iter().filter(|(_, r)| *r).map(|(m, _)| m.as_str()).collect();
        assert_eq!(
            retried,
            ["upstream answered 408 Request Timeout", "HTTP 409: conflict, try again", "(409)"],
            "{cases:?}"
        );
        // and by status: a 409 response is retried
        server.route(
            "/compat",
            vec![Resp::status(409, r#"{"error":{"message":"busy"}}"#), Resp::sse(fixture("openai-compat.sse"))],
        );
        assert_fixture_message("compat", &stream(&h, "compat/reasoner-model").await, 0);
        assert_eq!(server.count("/compat"), 2);
        h.shutdown().await;
    })
    .await
}

/// A compatible endpoint that ends the stream with `finish_reason: "network_error"` failed in
/// transit: retried, and the partial text isn't kept twice.
#[tokio::test]
async fn compat_network_error_finish_is_retried() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let broken = compat_events(&[
            compat_text("Reading"),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"network_error"}]}),
        ]);
        server.route("/compat", vec![Resp::sse(broken), Resp::sse(fixture("openai-compat.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "compat/reasoner-model").await;
        assert_fixture_message("compat", &msg, 0);
        let texts = msg["content"].as_array().unwrap().iter().filter(|b| b["type"] == "text").count();
        assert_eq!(texts, 1, "{msg}");
        assert_eq!(server.count("/compat"), 2);
        h.shutdown().await;
    })
    .await
}

/// A text-only stream on one wire, its frames split at `stall_at` (the byte after the frame
/// carrying `text`'s delta).
fn text_stream(wire: &str, text: &str) -> (String, usize) {
    let frames: Vec<String> = match wire {
        "openai" => vec![
            json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","delta":text}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":text,"annotations":[]}]}}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":5,"output_tokens":2}}}),
        ],
        _ => vec![
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":5,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ],
    }
    .into_iter()
    .map(|f| format!("event: {}\ndata: {f}\n\n", f["type"].as_str().unwrap()))
    .collect();
    let stall_at = frames[..3].iter().map(String::len).sum();
    (frames.concat(), stall_at)
}

/// the text a
/// failed attempt already streamed reaches the sink before the failure, the retry tells the UI
/// to reset it (`llm/retry.reset`), and only the retried answer is kept. The first response
/// delivers one complete text delta and then goes silent until the idle watchdog fires.
#[tokio::test]
async fn text_streamed_before_an_idle_failure_reaches_the_sink_and_is_reset_on_retry() {
    for (wire, model) in [("openai", "openai/gpt-6.1-terra"), ("anthropic", "anthropic/claude-sonnet-5-5")] {
        local(async {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let (first, stall_at) = text_stream(wire, "FIRST_PARTIAL");
            let (retried, _) = text_stream(wire, "FINAL");
            // wire_server: b — silent after the first text delta (an idle stream, not a cut)
            server.route(&format!("/{wire}"), vec![Resp::sse(first).stall(stall_at, 5000), Resp::sse(retried)]);
            let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "stream_idle_timeout_ms": 300 } } }))
                .await;
            expose(&h);
            let (seen, text): (String, String) = eval(
                &h,
                &format!(
                    r#"local seen = {{}}
                       C.cordis:on("step/completed", function(ev) if ev.will_retry then seen[#seen + 1] = "retry reset=" .. tostring(ev.reset) end end)
                       local m = assert(LLM:resolve("{model}"))
                       local msg = LLM:stream({{ model = m, system = "S", turn_id = "turn-1", step_id = "step-1",
                           messages = {{ {{ role = "user", content = {{ {{ type = "text", text = "hi" }} }} }} }} }},
                           function(ev) if ev.type == "text_delta" then seen[#seen + 1] = "text " .. ev.delta end end)
                       local text = {{}}
                       for _, b in ipairs(msg.content or {{}}) do if b.type == "text" then text[#text + 1] = b.text end end
                       return table.concat(seen, " | "), table.concat(text)"#
                ),
            )
            .await;
            assert_eq!(server.count(&format!("/{wire}")), 2, "{wire}: one idle failure, one retry");
            assert_eq!(
                seen, "text FIRST_PARTIAL | retry reset=true | text FINAL",
                "{wire}: the failed attempt's text must reach the sink before the retry resets it"
            );
            assert_eq!(text, "FINAL", "{wire}: the half-streamed text must not be kept");
            h.shutdown().await;
        })
        .await;
    }
}

#[tokio::test]
async fn retry_emits_reset_true_after_partial_stream_and_false_before_output() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let full = fixture("openai-responses.sse");
        let cut = full.find("it now.").unwrap() + 40;
        server.route("/openai", vec![Resp::sse(full.clone()).cut(cut), Resp::sse(full)]);
        server.route("/google", vec![Resp::status(500, "{}"), Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        exec(
            &h,
            r#"
RESETS = {}
mare.on("step/completed", function(e) if e.will_retry then RESETS[#RESETS + 1] = e.reset end end)
"#,
        )
        .await;
        assert_fixture_message("openai", &stream(&h, "openai/gpt-6.1-terra").await, 0);
        assert_fixture_message("google", &stream(&h, "google/gemini-2.5-pro").await, 0);
        let resets: Vec<bool> = eval(&h, "return RESETS").await;
        assert_eq!(resets, [true, false], "partial stream sets reset=true; pre-output error sets reset=false");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn persist_failure_in_on_attempt_stops_without_retrying() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/google", vec![Resp::status(500, "{}"), Resp::sse(fixture("google.sse"))]);
        server.route("/compat", vec![Resp::status(500, "{}"), Resp::sse(fixture("openai-compat.sse"))]);
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": ["anthropic/claude-sonnet-5-5"],
                "providers": {
                    "compat": {
                        "api_key": { "cmd": ["sh", "-c", "printf test-cmd-key"] },
                        "refresh_interval_ms": 60000
                    }
                }
            }),
        )
        .await;
        expose(&h);

        // 1. Network retry: before_retry returning false stops BOTH retry and configured fallback.
        let v_false: mlua::Value = eval(
            &h,
            r#"
local m = assert(LLM:resolve("google/gemini-2.5-pro"))
return LLM:stream({
    model = m,
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
}, function() end, {
    before_retry = function() return false end,
})
"#,
        )
        .await;
        let msg_false = mare_shared::lua::lua_to_json(h.lua(), v_false).unwrap();
        assert_eq!(msg_false["stop_reason"], "error", "{msg_false}");
        assert_eq!(msg_false["error_kind"], "persist", "{msg_false}");
        assert_eq!(server.count("/google"), 1, "before_retry returning false must not send a second request");
        assert_eq!(server.count("/anthropic"), 0, "persist failure must stop fallback chain too");

        // 2. Network retry: before_retry throwing stops BOTH retry and configured fallback.
        let v_err: mlua::Value = eval(
            &h,
            r#"
local m = assert(LLM:resolve("compat/reasoner-model"))
return LLM:stream({
    model = m,
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
}, function() end, {
    before_retry = function() error("disk full") end,
})
"#,
        )
        .await;
        let msg_err = mare_shared::lua::lua_to_json(h.lua(), v_err).unwrap();
        assert_eq!(msg_err["stop_reason"], "error", "{msg_err}");
        assert_eq!(msg_err["error_kind"], "persist", "{msg_err}");
        assert_eq!(server.count("/compat"), 1, "before_retry throwing must not send a second request");
        assert_eq!(server.count("/anthropic"), 0, "before_retry error must stop fallback chain too");

        // 3. Auth-refresh resend (401 on cmd-auth provider) ALSO runs before_retry and stops on false.
        let auth_server = MockServer::start().await;
        auth_server.route("/compat", vec![Resp::status(401, "{}"), Resp::sse(fixture("openai-compat.sse"))]);
        auth_server.route("/anthropic", vec![Resp::sse(fixture("anthropic.sse"))]);
        let h_auth = provider_host(
            &mut env,
            &auth_server,
            json!({
                "fallback_models": ["anthropic/claude-sonnet-5-5"],
                "providers": {
                    "compat": {
                        "api_key": { "cmd": ["sh", "-c", "printf test-cmd-key"] },
                        "refresh_interval_ms": 60000
                    }
                }
            }),
        )
        .await;
        expose(&h_auth);
        let v_auth: mlua::Value = eval(
            &h_auth,
            r#"
AUTH_BEFORE_RETRY_CALLS = 0
local m = assert(LLM:resolve("compat/reasoner-model"))
return LLM:stream({
    model = m,
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
}, function() end, {
    before_retry = function()
        AUTH_BEFORE_RETRY_CALLS = AUTH_BEFORE_RETRY_CALLS + 1
        return false
    end,
})
"#,
        )
        .await;
        let msg_auth = mare_shared::lua::lua_to_json(h_auth.lua(), v_auth).unwrap();
        assert_eq!(msg_auth["error_kind"], "persist", "{msg_auth}");
        let calls: i64 = h_auth.lua().globals().get("AUTH_BEFORE_RETRY_CALLS").unwrap();
        assert_eq!(calls, 1, "auth-refresh resend must consult before_retry");
        assert_eq!(auth_server.count("/compat"), 1, "false before_retry must block auth-refresh resend");
        assert_eq!(auth_server.count("/anthropic"), 0, "blocked auth-refresh must not trigger fallback");
        h_auth.shutdown().await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn llm_exponential_backoff_sequence_is_pinned_with_paused_time() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/google",
            vec![
                Resp::status(500, "{}"),
                Resp::status(500, "{}"),
                Resp::status(500, "{}"),
                Resp::sse(fixture("google.sse")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retry_base_ms": 100, "retry_max_ms": 250, "retries": 3 } } }),
        )
        .await;
        exec(&h, r#"DELAYS = {}; mare.on("step/completed", function(e) if e.will_retry then DELAYS[#DELAYS + 1] = e.delay_ms end end)"#).await;
        assert_fixture_message("google", &stream(&h, "google/gemini-2.5-pro").await, 0);
        assert_eq!(server.count("/google"), 4);
        let delays: Vec<f64> = eval(&h, "return DELAYS").await;
        assert_eq!(delays.len(), 3, "{delays:?}");
        assert!((90.0..=110.0).contains(&delays[0]), "attempt 1: {delays:?}");
        assert!((180.0..=220.0).contains(&delays[1]), "attempt 2: {delays:?}");
        assert!((225.0..=250.0).contains(&delays[2]), "attempt 3 clamped at cap: {delays:?}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn prepare_backoff_sequence_and_budget_are_pinned_with_paused_time() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let times = Arc::new(std::sync::Mutex::new(Vec::<tokio::time::Instant>::new()));
        let times_srv = times.clone();
        let auth_srv = tokio::spawn(async move {
            let err_body = r#"{"error":"temporarily_unavailable"}"#;
            let ok_body = r#"{"access_token":"new-access","refresh_token":"r2","expires_in":3600}"#;
            let err_resp = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                err_body.len()
            );
            let ok_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_body}",
                ok_body.len()
            );
            let responses = [
                err_resp.as_str(),
                err_resp.as_str(),
                ok_resp.as_str(),
                // Second prepare() call: 4x 503 to verify RETRIES=2 stops after 3 attempts (1 + 2).
                err_resp.as_str(),
                err_resp.as_str(),
                err_resp.as_str(),
                err_resp.as_str(),
            ];
            for resp in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                times_srv.lock().unwrap().push(tokio::time::Instant::now());
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        let base = server.base.clone();
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-openai": { "codex_base_url": format!("{base}/codex"), "auth_base_url": format!("http://{addr}") } } }),
        )
        .await;
        let ok: bool = eval(
            &h,
            r#"
mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1, ["openai-codex"] = { type = "oauth", access = "old", refresh = "r1", expires = 0, account_id = "acct" } }), { mode = 384 })
local ok = LLM:prepare(assert(LLM:resolve("openai/gpt-6.1-terra")))
return ok == true
"#,
        )
        .await;
        assert!(ok, "prepare must succeed after 2 retries");
        let seen1 = {
            let mut guard = times.lock().unwrap();
            let v = guard.clone();
            guard.clear();
            v
        };
        assert_eq!(seen1.len(), 3, "1 initial + 2 retries: {seen1:?}");
        let d1 = seen1[1].duration_since(seen1[0]);
        let d2 = seen1[2].duration_since(seen1[1]);
        assert!(d1 >= std::time::Duration::from_millis(250) && d1 < std::time::Duration::from_millis(700), "first interval ~250ms: {d1:?}");
        assert!(d2 >= std::time::Duration::from_millis(1000) && d2 < std::time::Duration::from_millis(1600), "second interval ~1000ms: {d2:?}");
        assert!(d2 > d1 * 2, "second interval must reflect 4x exponential backoff over first: d1={d1:?}, d2={d2:?}");

        // Counter-example: exceeding RETRIES = 2 stops retrying after 3 requests (1 initial + 2 retries).
        let ok_exhausted: bool = eval(
            &h,
            r#"
mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1, ["openai-codex"] = { type = "oauth", access = "old", refresh = "r1", expires = 0, account_id = "acct" } }), { mode = 384 })
local ok = LLM:prepare(assert(LLM:resolve("openai/gpt-6.1-terra")))
return ok == true
"#,
        )
        .await;
        assert!(ok_exhausted, "prepare proceeds with cached token after exhausting RETRIES=2");
        let seen2 = times.lock().unwrap().clone();
        assert_eq!(seen2.len(), 3, "exhausting RETRIES=2 must stop after 3 requests (1 initial + 2 retries): {seen2:?}");
        auth_srv.abort();
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn insufficient_quota_is_classified_as_quota_and_openai_compact_retries_401_and_redacts() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let quota_body = r#"{"error":{"type":"insufficient_quota","code":"insufficient_quota","message":"quota gone Bearer sk-ABCDEFGHIJKLMNOPQRSTUVWX"}}"#;
        server.route(
            "/openai/responses/compact",
            vec![Resp::status(502, "bad gateway Bearer sk-ABCDEFGHIJKLMNOPQRSTUVWX")],
        );
        server.route("/openai/responses", vec![Resp::status(429, quota_body)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(msg["stop_reason"], "error");
        assert_eq!(msg["error_kind"], "quota", "insufficient_quota must classify as quota: {msg}");
        assert!(!msg["error"].as_str().unwrap_or("").contains("sk-ABC"), "API error must redact secret: {msg}");

        // /responses/compact redacts error snippets cleanly
        let (ok, err, kind): (bool, String, String) = eval(
            &h,
            r#"
            local ok, res, kind = LLM:compact_remote({
                model = assert(LLM:resolve("openai/gpt-6.1-terra")),
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            })
            return ok ~= nil, tostring(res), tostring(kind)
            "#,
        )
        .await;
        assert!(!ok);
        assert_eq!(kind, "server");
        assert!(!err.contains("sk-ABC"), "compact error must redact secrets: {err}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn google_lowers_tool_choice_none_and_rejects_empty_function_call_name() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let bad_sse = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"args\":{\"x\":1}}}]},\"finishReason\":\"STOP\"}]}\n\n";
        server.route("/google", vec![Resp::sse(fixture("google.sse")), Resp::sse(bad_sse)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let ok: bool = eval(
            &h,
            r#"
            local res = LLM:complete({
                model = assert(LLM:resolve("google/gemini-2.5-pro")),
                tool_choice = "none",
                messages = { { role = "user", content = { { type = "text", text = "summarize" } } } },
            })
            return res.stop_reason ~= "error"
            "#,
        )
        .await;
        assert!(ok);
        let req = server.requests().into_iter().find(|r| r.path.contains("/google")).unwrap();
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["toolConfig"]["functionCallingConfig"]["mode"], "NONE", "{body}");

        // Reject missing fc.name cleanly as error
        let msg = stream(&h, "google/gemini-2.5-pro").await;
        assert_eq!(msg["stop_reason"], "error", "empty/nil fc.name must fail: {msg}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn anthropic_clamps_budget_thinking_to_max_output_and_reply_cap() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let cap_err = r#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and max_tokens exceed context limit: 1000 + 4000 > 3048"}}"#;
        server.route("/anthropic", vec![Resp::status(400, cap_err), Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let (ok, why): (bool, String) = eval(
            &h,
            r#"
            local m = assert(LLM:resolve("anthropic/claude-sonnet-5-5"))
            m.max_output = 4000
            m.adaptive = false
            local res = LLM:complete({
                model = m,
                effort = "high",
                messages = { { role = "user", content = { { type = "text", text = "think" } } } },
            })
            return res.stop_reason == "stop", mare.json.encode(res)
            "#,
        )
        .await;
        assert!(ok, "{why}");
        let reqs: Vec<_> = server.requests().into_iter().filter(|r| r.path.starts_with("/anthropic")).collect();
        assert_eq!(reqs.len(), 2);
        let b1: serde_json::Value = serde_json::from_str(&reqs[0].body).unwrap();
        let b2: serde_json::Value = serde_json::from_str(&reqs[1].body).unwrap();
        assert!(b1["max_tokens"].as_i64().unwrap() <= 4000, "{b1}");
        assert!(b1["thinking"]["budget_tokens"].as_i64().unwrap() < b1["max_tokens"].as_i64().unwrap(), "{b1}");
        assert!(b2["max_tokens"].as_i64().unwrap() <= 2048, "{b2}");
        assert!(b2["thinking"]["budget_tokens"].as_i64().unwrap() < b2["max_tokens"].as_i64().unwrap(), "{b2}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn history_defers_textified_removed_results_and_send_forwards_ws_timeouts() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(&mut env, &server, json!({})).await;
        expose(&h);
        let (roles, ws_ok): (Vec<String>, bool) = eval(
            &h,
            r#"
            local m = assert(LLM:resolve("openai/gpt-6.1-terra"))
            local transformed = LLM:transform_messages({
                { role = "user", content = { { type = "text", text = "go" } } },
                { role = "assistant", content = {
                    { type = "tool_call", id = "c_removed", name = "old_tool", arguments = {} },
                    { type = "tool_call", id = "c_kept", name = "ls", arguments = {} },
                } },
                { role = "tool_result", tool_call_id = "c_removed", content = { { type = "text", text = "removed out" } } },
                { role = "tool_result", tool_call_id = "c_kept", content = { { type = "text", text = "kept out" } } },
            }, m, { { name = "ls", parameters = { type = "object" } } })
            local roles = {}
            for _, msg in ipairs(transformed) do
                roles[#roles + 1] = msg.role
            end

            local seen = nil
            C.cordis:on("provider/transport", function(ev)
                seen = { idle = ev.idle_timeout_ms, conn = ev.connect_timeout_ms }
                return { aborted = true, message = "probe" }
            end)
            pcall(function()
                LLM:complete({
                    model = m,
                    idle_timeout_ms = 12345,
                    messages = { { role = "user", content = { { type = "text", text = "ws" } } } },
                })
            end)
            return roles, seen ~= nil and seen.idle == 12345
            "#,
        )
        .await;
        assert_eq!(roles, vec!["user", "assistant", "tool_result", "user"], "textified removed result must trail contiguous tool_results: {roles:?}");
        assert!(ws_ok, "provider/transport must receive idle_timeout_ms");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn singleflight_refresh_upgrades_force_when_forced_caller_joins_non_force_flight() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(&mut env, &server, json!({})).await;
        let (c1, c2, calls): (String, String, i64) = eval(
            &h,
            r#"
            local future_ms = mare.task.now() + 3600 * 1000
            mare.fs.write(mare.paths.auth, mare.json.encode({
                version = 1,
                ["openai-codex"] = { type = "oauth", access = "tok-0", refresh = "r0", expires = future_ms, account_id = "acct" }
            }), { mode = 384 })
            local entered_tx, entered_rx = mare.task.channel()
            local rel_tx, rel_rx = mare.task.channel()
            local calls = 0
            local function refresh_fn(cur)
                calls = calls + 1
                if calls == 1 then
                    entered_tx:send(true)
                    rel_rx:recv()
                end
                return { type = "oauth", access = "tok-" .. calls, refresh = "r" .. calls, expires = future_ms, account_id = "acct" }
            end
            -- Task 1 starts an initial forced/expired refresh returning tok-1 (simulating a flight returning tok-1
            -- when initial for Task 2 is tok-1, OR Task 1 non-force when expired -> valid concurrently).
            -- Simulate non-force flight that sees another valid token (tok-0) while holding lock, joined by forced caller:
            local lock_entered_tx, lock_entered_rx = mare.task.channel()
            local lock_rel_tx, lock_rel_rx = mare.task.channel()
            local t1 = mare.task.spawn(function()
                return LLM:refresh_credential("openai", "openai-codex", refresh_fn, {
                    valid = function()
                        return false
                    end,
                    force = false,
                })
            end)
            -- Let t1 acquire flight and reach refresh_fn or second valid() via direct file lock contention:
            -- Simpler deterministic race: t1 waits in refresh_fn producing tok-1, while t2 with initial=tok-0 joins with force=true,
            -- and we also verify a forced caller joining an already-dispatched flight whose result equals its rejected initial retries!
            entered_rx:recv()
            local t2 = mare.task.spawn(function()
                return LLM:refresh_credential("openai", "openai-codex", refresh_fn, {
                    valid = function() return true end,
                    force = true,
                })
            end)
            mare.task.sleep(10)
            rel_tx:send(true)
            local r1 = t1:wait()
            local r2 = t2:wait()
            -- Now verify joining a non-force flight that skips refresh because another process wrote a valid (but rejected) token:
            -- If t3 non-force sees valid=false initially, enters flight, then t4 force=true joins before t3 checks valid(current):
            -- flight.force was upgraded to true so refresh_fn runs!
            local auth_before = mare.json.encode({
                version = 1,
                ["openai-codex"] = { type = "oauth", access = "rejected-tok", refresh = "rx", expires = future_ms, account_id = "acct" }
            })
            mare.fs.write(mare.paths.auth, auth_before, { mode = 384 })
            local l = mare.lock.file(mare.paths.auth .. ".lock", { timeout_ms = 5000 })
            local flip = 0
            local t3 = mare.task.spawn(function()
                return LLM:refresh_credential("openai", "openai-codex", refresh_fn, {
                    valid = function(c)
                        flip = flip + 1
                        -- outer check (flip==1) returns false so t3 enters flight; inner check after lock returns true!
                        return flip > 1
                    end,
                    force = false,
                })
            end)
            mare.task.sleep(20)
            local t4 = mare.task.spawn(function()
                return LLM:refresh_credential("openai", "openai-codex", refresh_fn, {
                    valid = function() return true end,
                    force = true,
                })
            end)
            mare.task.sleep(20)
            l:release()
            local r3 = t3:wait()
            local r4 = t4:wait()
            return r3.access, r4.access, calls
            "#,
        )
        .await;
        assert_ne!(c1, "rejected-tok", "upgraded flight must refresh past rejected-tok: c1={c1}, c2={c2}");
        assert_ne!(c2, "rejected-tok", "forced caller must never receive stale rejected token: c2={c2}");
        assert!(calls >= 2, "expected forced refresh invocation, calls={calls}");
        h.shutdown().await;
    })
    .await
}

/// Non-rate-limit errors must not parse "try again in ..." from the error body, while
/// genuine rate-limit errors still honor it.
#[tokio::test]
async fn non_rate_limit_error_does_not_parse_try_again_in_from_body() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sse_server_err = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"Temporary internal failure, please try again in 90s\"}}\n\n";
        let sse_rate_limit = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"Rate limited, please try again in 90s\"}}\n\n";
        server.route(
            "/anthropic",
            vec![
                Resp::sse(sse_server_err),
                Resp::sse(fixture("anthropic.sse")),
                Resp::sse(sse_rate_limit),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "llm": { "retry_base_ms": 20, "retry_after_max_ms": 5000 } } }),
        )
        .await;
        let msg = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_fixture_message("anthropic", &msg, 5);
        assert_eq!(server.count("/anthropic"), 2, "non-rate-limit stream error must ignore 90s text and retry");

        let rl = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(rl["stop_reason"], "error", "{rl}");
        assert!(
            rl["error"].as_str().unwrap_or("").contains("asked to wait 90s"),
            "rate-limit stream error must still honor try-again-in text: {rl}"
        );
        assert_eq!(server.count("/anthropic"), 3, "rate-limit error over delay cap must fail without retrying");
        h.shutdown().await;
    })
    .await
}

/// Response-header timeout fires when a server stalls before sending
/// headers, and compat + Google streams both retry when their SSE body stalls past the idle cap.
#[tokio::test]
async fn response_header_timeout_and_compat_google_idle_streams_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let hold_headers = std::sync::Arc::new(tokio::sync::Notify::new());
        server.route(
            "/openai",
            vec![
                Resp::sse(fixture("openai-responses.sse")).hold(hold_headers.clone()),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        server.route(
            "/compat",
            vec![Resp::sse(fixture("openai-compat.sse")).stall(40, 5000), Resp::sse(fixture("openai-compat.sse"))],
        );
        server
            .route("/google", vec![Resp::sse(fixture("google.sse")).stall(40, 5000), Resp::sse(fixture("google.sse"))]);
        let h =
            provider_host(&mut env, &server, json!({ "plugins": { "llm": { "stream_idle_timeout_ms": 200 } } })).await;

        let oa = stream(&h, "openai/gpt-6.1-terra").await;
        assert_fixture_message("openai", &oa, 0);
        assert_eq!(server.count("/openai"), 2, "stalled response headers must time out and retry");
        hold_headers.notify_one();

        let compat = stream(&h, "compat/reasoner-model").await;
        assert_fixture_message("compat", &compat, 0);
        assert_eq!(server.count("/compat"), 2, "stalled compat stream must time out and retry");

        let google = stream(&h, "google/gemini-2.5-pro").await;
        assert_fixture_message("google", &google, 0);
        assert_eq!(server.count("/google"), 2, "stalled Google stream must time out and retry");
        h.shutdown().await;
    })
    .await
}

/// HTTP 408 status is classified as retryable by status code alone, even when
/// the response body contains no timeout wording.
#[tokio::test]
async fn http_408_without_timeout_text_is_retried() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![Resp::status(408, r#"{"error":{"message":"opaque"}}"#), Resp::sse(fixture("openai-compat.sse"))],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "compat/reasoner-model").await;
        assert_fixture_message("compat", &msg, 0);
        assert_eq!(server.count("/compat"), 2, "HTTP 408 must retry by status code alone");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn llm_stream_control_supports_prepare_fallback_tools_selected_before_retry_and_reset() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": ["ctrl_prov_b/m2"],
                "plugins": { "llm": { "retries": 1, "retry_base_ms": 1 } },
            }),
        )
        .await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local BANNED = {
                "_rebuild_tool_declarations",
                "_on_wire_tools_filtered",
                "_usage_owner",
                "_usage_at",
                "_reply_cap",
                "_default_first_event_timeout_ms",
                "_tools_constrained",
                "on_attempt",
                "on_reset",
            }
            local saw_banned = nil
            C.cordis:on("provider/request", function(wire) return wire end)
            local p1_calls = 0
            local sink_events = {}
            local before_retry_calls = {}
            local reset_calls = {}
            local prepare_fb_model = nil
            local selected_lists = {}

            LLM:register_provider({
                provider = "ctrl_prov_a",
                is_configured = function() return true end,
                models = { { model_id = "m1", name = "M1", max_output = 4096, context_window = 128000 } },
                stream = function(req, sink)
                    for _, k in ipairs(BANNED) do
                        if req[k] ~= nil then saw_banned = k end
                    end
                    p1_calls = p1_calls + 1
                    sink({ type = "tools_selected", names = {} })
                    sink({ type = "text_delta", delta = "partial" })
                    error({ message = "429 rate limit", kind = "rate_limit", retryable = true, _classified = true })
                end,
            })
            LLM:register_provider({
                provider = "ctrl_prov_b",
                is_configured = function() return true end,
                models = { { model_id = "m2", name = "M2", max_output = 256, context_window = 4096 } },
                stream = function(req, sink)
                    for _, k in ipairs(BANNED) do
                        if req[k] ~= nil then saw_banned = k end
                    end
                    sink({ type = "tools_selected", names = { "kept_tool" } })
                    sink({ type = "text_delta", delta = "final" })
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "final" } } }
                end,
            })

            local m1 = assert(LLM:resolve("ctrl_prov_a/m1"))
            local req = {
                model = m1,
                retries = 1,
                tools = { { name = "kept_tool", description = "k", parameters = { type = "object", properties = {} } } },
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }
            local res = LLM:stream(req, function(ev)
                sink_events[#sink_events + 1] = ev.type
            end, {
                before_retry = function(n)
                    before_retry_calls[#before_retry_calls + 1] = n
                    return true
                end,
                reset = function(status)
                    reset_calls[#reset_calls + 1] = status
                end,
                tools_selected = function(names)
                    selected_lists[#selected_lists + 1] = names
                end,
                prepare_fallback = function(fb_req)
                    prepare_fb_model = fb_req.model.ref
                    -- Return a brand-new table to verify usage attribution preservation.
                    return {
                        model = fb_req.model,
                        messages = fb_req.messages,
                        tools = fb_req.tools,
                    }
                end,
            })
            assert(saw_banned == nil, "banned field leaked onto req: " .. tostring(saw_banned))
            assert(#before_retry_calls == 1 and before_retry_calls[1] == 1, "expected 1 before_retry")
            -- Both normal retry (attempt 1 -> 2 without turn_id/step_id) and fallback invoke reset("failed").
            assert(#reset_calls == 2 and reset_calls[1] == "failed" and reset_calls[2] == "failed",
                "expected reset('failed') on both normal retry and fallback, got: " .. #reset_calls)
            assert(prepare_fb_model == "ctrl_prov_b/m2", "expected prepare_fallback model ref")
            -- Attempt 1 filtered {}, retry attempt 2 reset to {"kept_tool"} then filtered {}, fallback reset to {"kept_tool"} then filtered {"kept_tool"}.
            assert(#selected_lists == 5, "expected 5 tools_selected callbacks (filter, retry-reset, filter, fallback-reset, fallback-filter): " .. #selected_lists)
            assert(#selected_lists[1] == 0 and selected_lists[2][1] == "kept_tool" and #selected_lists[3] == 0 and selected_lists[4][1] == "kept_tool" and selected_lists[5][1] == "kept_tool")
            for _, t in ipairs(sink_events) do
                assert(t ~= "tools_selected", "tools_selected control event must not reach caller sink")
            end
            return res.stop_reason == "stop"
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn attempt_reset_restores_executable_tool_bindings_and_isolates_overlapping_streams() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": { "llm": { "retries": 1, "retry_base_ms": 1 } },
            }),
        )
        .await;
        expose(&h);
        {
            let barrier = std::sync::Arc::new(tokio::sync::Notify::new());
            let signaled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let b_wait = barrier.clone();
            let s_wait = signaled.clone();
            let b_sig = barrier.clone();
            let s_sig = signaled.clone();
            h.lua()
                .globals()
                .set(
                    "WAIT_BARRIER",
                    mare_shared::lua::reg::test_async_fn(h.lua(), move |_, ()| {
                        let b = b_wait.clone();
                        let s = s_wait.clone();
                        async move {
                            while !s.load(std::sync::atomic::Ordering::Acquire) {
                                b.notified().await;
                            }
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            h.lua()
                .globals()
                .set(
                    "SIGNAL_BARRIER",
                    mare_shared::lua::reg::test_sync_fn(h.lua(), move |_, ()| {
                        s_sig.store(true, std::sync::atomic::Ordering::Release);
                        b_sig.notify_waiters();
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
        }
        let ok: bool = eval(
            &h,
            r#"
            local tools_svc = C.cordis:get("tools")
            local ran_a, ran_b = 0, 0
            tools_svc:register("probe_a", {
                description = "probe A",
                parameters = { type = "object", properties = {} },
                side_effect = "read",
                idempotent = true,
                execute = function()
                    ran_a = ran_a + 1
                    return { content = "ran-probe-a" }
                end,
            })
            tools_svc:register("probe_b", {
                description = "probe B",
                parameters = { type = "object", properties = {} },
                side_effect = "read",
                idempotent = true,
                execute = function()
                    ran_b = ran_b + 1
                    return { content = "ran-probe-b" }
                end,
            })

            -- Part A: In a real agent prompt, attempt 1 filters to empty {}, fails, and retry attempt 2
            -- uses an unfiltered path (never emits tools_selected). Agent must restore original executable
            -- bindings and run `probe_a` on attempt 2's tool_use response.
            local calls = 0
            LLM:register_provider({
                provider = "reset_prov",
                is_configured = function() return true end,
                models = { { model_id = "m1", name = "M1", max_output = 4096, context_window = 128000 } },
                stream = function(req, sink)
                    calls = calls + 1
                    if calls == 1 then
                        sink({ type = "tools_selected", names = {} })
                        error({ message = "transient", kind = "server", retryable = true, _classified = true })
                    elseif calls == 2 then
                        -- Unfiltered attempt 2: emits NO tools_selected, issues tool_call for probe_a.
                        return {
                            role = "assistant",
                            stop_reason = "tool_use",
                            content = { { type = "tool_call", id = "tc-1", name = "probe_a", arguments = {} } },
                        }
                    end
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done-a" } } }
                end,
            })
            assert(LLM:set_model("reset_prov/m1", { save = false }))
            local agent_svc = C.cordis:get("agent")
            agent_svc:prompt("run probe_a", {})
            local turn_res = agent_svc:wait()
            assert(turn_res and turn_res.error == nil, "agent turn error: " .. mare.json.encode(turn_res or {}))
            assert(ran_a == 1, "retry attempt 2 must restore original executable binding for probe_a, got: " .. ran_a)

            -- Part B: Overlapping concurrent llm:stream calls filter disjoint subsets independently and
            -- enforce separate executable binding maps (synchronized via deterministic barrier).
            local s1_entered = false
            local s2_done = false
            LLM:register_provider({
                provider = "overlap_prov",
                is_configured = function() return true end,
                models = { { model_id = "m1", name = "M1", max_output = 4096, context_window = 128000 } },
                stream = function(req, sink)
                    local tag = req.messages[1].content[1].text
                    if tag == "stream-1" then
                        sink({ type = "tools_selected", names = { "probe_a" } })
                        s1_entered = true
                        WAIT_BARRIER()
                        return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "s1" } } }
                    else
                        sink({ type = "tools_selected", names = { "probe_b" } })
                        s2_done = true
                        SIGNAL_BARRIER()
                        return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "s2" } } }
                    end
                end,
            })
            local m_ov = assert(LLM:resolve("overlap_prov/m1"))
            local reg_defs = tools_svc:definitions()
            local pair_defs = {}
            for _, d in ipairs(reg_defs) do
                if d.name == "probe_a" or d.name == "probe_b" then
                    pair_defs[#pair_defs + 1] = d
                end
            end
            local function make_req_and_bindings(tag)
                local base, wire = tools_svc:bind_declarations(pair_defs)
                local active = base
                local req = {
                    model = m_ov,
                    tools = wire,
                    messages = { { role = "user", content = { { type = "text", text = tag } } } },
                }
                local ctrl = {
                    tools_selected = function(names)
                        local keep = {}
                        for _, n in ipairs(names) do keep[n] = true end
                        local narrowed = {}
                        for n, b in pairs(base) do if keep[n] then narrowed[n] = b end end
                        active = narrowed
                    end,
                }
                return req, ctrl, function() return active end
            end
            local r1, c1, get1 = make_req_and_bindings("stream-1")
            local r2, c2, get2 = make_req_and_bindings("stream-2")
            local t1 = mare.task.spawn(function() return LLM:stream(r1, function() end, c1) end)
            local t2 = mare.task.spawn(function() return LLM:stream(r2, function() end, c2) end)
            local out = { t1:wait(), t2:wait() }
            assert(out[1].stop_reason == "stop" and out[2].stop_reason == "stop")
            local b1, b2 = get1(), get2()
            assert(b1.probe_a ~= nil and b1.probe_b == nil, "stream 1 must only retain probe_a")
            assert(b2.probe_b ~= nil and b2.probe_a == nil, "stream 2 must only retain probe_b")
            local res1 = tools_svc:execute({ id = "c1", name = "probe_a", arguments = {} }, { declarations = b1 })
            assert(not res1.is_error and ran_a == 2, "stream 1 must execute probe_a")
            local err1 = tools_svc:execute({ id = "c2", name = "probe_b", arguments = {} }, { declarations = b1 })
            assert(err1.is_error and ran_b == 0, "stream 1 must NOT execute probe_b")
            local res2 = tools_svc:execute({ id = "c3", name = "probe_b", arguments = {} }, { declarations = b2 })
            assert(not res2.is_error and ran_b == 1, "stream 2 must execute probe_b")
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn prepare_fallback_new_table_preserves_side_usage_and_nested_send_meta_unwinds_cleanly() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/compat", vec![Resp::sse(fixture("openai-compat.sse")), Resp::sse(fixture("openai-compat.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": ["compat/reasoner-model"],
                "plugins": { "llm": { "retries": 1, "retry_base_ms": 1 } },
            }),
        )
        .await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local sess = C.cordis:get("session")
            local info = assert(sess:info())
            local usage_events = {}
            C.cordis:on("llm/usage", function(ev)
                usage_events[#usage_events + 1] = ev
            end)

            local prim_calls = 0
            LLM:register_provider({
                provider = "usage_prim",
                is_configured = function() return true end,
                models = { { model_id = "m1", name = "M1", max_output = 4096, min_output_tokens = 100, context_window = 128000 } },
                stream = function()
                    prim_calls = prim_calls + 1
                    if prim_calls == 1 then
                        -- Triggers reply_cap = 111 on the retry attempt of usage_prim.
                        error({ message = "too long", kind = "context_overflow", reply_left = 111, _classified = true })
                    end
                    -- Attempt 2 runs with outer reply_cap = 111 active on usage_prim: a nested HTTP-wire
                    -- call in the same coroutine must NOT inherit outer reply_cap = 111, and outer's
                    -- error unwind must clear send_meta before fallback runs.
                    local inner_res = LLM:stream({
                        model = assert(LLM:resolve("compat/reasoner-model")),
                        max_tokens = 999,
                        messages = { { role = "user", content = { { type = "text", text = "nested" } } } },
                    }, function() end)
                    assert(inner_res.stop_reason == "tool_use", tostring(inner_res.error))
                    error({ message = "429 quota", kind = "quota", retryable = false, _classified = true })
                end,
            })
            local m1 = assert(LLM:resolve("usage_prim/m1"))
            local res = LLM:stream({
                model = m1,
                purpose = "side",
                max_tokens = 888,
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end, {
                prepare_fallback = function(fb_req)
                    -- Deliberately construct a brand-new table instead of returning fb_req.
                    return {
                        model = fb_req.model,
                        purpose = "side",
                        max_tokens = 777,
                        messages = fb_req.messages,
                    }
                end,
            })
            assert(res.stop_reason == "tool_use", tostring(res.error))
            assert(#usage_events == 2, "expected 2 usage events (nested + fallback), got " .. #usage_events)
            local fb_usage = usage_events[2]
            assert(fb_usage.session_id == info.session_id, "missing session_id on brand-new fallback req")
            assert(fb_usage.leaf_entry_id == info.leaf_entry_id, "missing leaf_entry_id on brand-new fallback req")
            return true
            "#,
        )
        .await;
        assert!(ok);
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2, "expected nested + fallback /compat HTTP calls: {reqs:?}");
        let nested_max = reqs[0].json()["max_tokens"].as_i64().or_else(|| reqs[0].json()["max_completion_tokens"].as_i64());
        let fb_max = reqs[1].json()["max_tokens"].as_i64().or_else(|| reqs[1].json()["max_completion_tokens"].as_i64());
        assert_eq!(nested_max, Some(999), "nested HTTP send must not inherit outer reply_cap=111: {}", reqs[0].json());
        assert_eq!(fb_max, Some(777), "fallback HTTP send after error unwind must not inherit reply_cap=111: {}", reqs[1].json());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn spec_retry_wire_reuse_preserves_selected_tools_and_unfiltered_prepare_fallback_resets_bindings() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        // 1. Real Anthropic wire: filter_tools omits `dropped_tool`, 400 triggers `spec.retry` wire
        // reuse (modifying thinking without calling encode_and_prepare), and 2nd response emits
        // tool_use for both `dropped_tool` (must fail!) and `kept_tool` (must succeed!).
        let anthropic_tool_calls = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_r1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-5-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n\
             event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_drop\",\"name\":\"dropped_tool\",\"input\":{}}}\n\n\
             event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
             event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_keep\",\"name\":\"kept_tool\",\"input\":{}}}\n\n\
             event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n\
             event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\n\
             event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let anthropic_done = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_r2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-5-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n\
             event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
             event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n\
             event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
             event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":2}}\n\n\
             event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        server.route(
            "/anthropic",
            vec![
                Resp::status(400, r#"{"error":{"type":"invalid_request_error","message":"thinking.type: disabled is not supported"}}"#),
                Resp::sse(anthropic_tool_calls),
                Resp::sse(anthropic_done),
                // Part 2: `spec.retry` stopped by before_retry returning false.
                Resp::status(400, r#"{"error":{"type":"invalid_request_error","message":"thinking.type: disabled is not supported"}}"#),
            ],
        );
        // Part 3: `on_unauthorized` stopped by before_retry returning false.
        server.route("/compat", vec![Resp::status(401, "{}"), Resp::sse(fixture("openai-compat.sse"))]);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "model": "anthropic/claude-sonnet-5-5",
                "plugins": { "llm": { "retries": 1, "retry_base_ms": 1 } },
            }),
        )
        .await;
        expose(&h);
        h.lua().globals().set("COMPAT_TEST_URL", format!("{}/compat/chat/completions", server.base)).unwrap();
        let ok: bool = eval(
            &h,
            r#"
            local tools_svc = C.cordis:get("tools")
            local kept_runs, dropped_runs = 0, 0
            tools_svc:register("kept_tool", {
                description = "kept",
                parameters = { type = "object", properties = {} },
                side_effect = "read",
                idempotent = true,
                execute = function()
                    kept_runs = kept_runs + 1
                    return { content = "ok" }
                end,
            })
            tools_svc:register("dropped_tool", {
                description = "dropped by anthropic filter_tools",
                external_schema = true,
                parameters = { type = "object", anyOf = { { type = "string" } } },
                side_effect = "read",
                idempotent = true,
                execute = function()
                    dropped_runs = dropped_runs + 1
                    return { content = "must-not-run" }
                end,
            })
            local seen_anth_req = false
            C.cordis:on("provider/request", function(wire)
                if wire and wire.provider == "anthropic" and type(wire.body) == "table" then
                    -- Force initial wire.body.thinking = disabled on first encode (cleared by spec.retry).
                    if not seen_anth_req then
                        seen_anth_req = true
                        wire.body.thinking = { type = "disabled" }
                    end
                end
                return wire
            end)

            -- Part 1: Full agent prompt hits Anthropic filter_tools + spec.retry wire reuse.
            local agent_svc = C.cordis:get("agent")
            agent_svc:prompt("call tools", {})
            local turn = agent_svc:wait()
            assert(turn and turn.error == nil, "agent error: " .. mare.json.encode(turn or {}))
            assert(kept_runs == 1, "kept_tool must execute once, got " .. kept_runs)
            assert(dropped_runs == 0, "dropped_tool must remain blocked after spec.retry wire reuse, got " .. dropped_runs)

            -- Part 2: `spec.retry` consults before_retry and stops on false without resending.
            seen_anth_req = false
            local m_anth = assert(LLM:resolve("anthropic/claude-sonnet-5-5"))
            local anth_before_retry = 0
            local r_spec_stop = LLM:stream({
                model = m_anth,
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end, {
                before_retry = function()
                    anth_before_retry = anth_before_retry + 1
                    return false
                end,
            })
            assert(anth_before_retry == 1, "spec.retry must call before_retry once, got " .. anth_before_retry)
            assert(r_spec_stop.error_kind == "persist", "false before_retry on spec.retry must fail as persist: " .. mare.json.encode(r_spec_stop))

            -- Part 3: `on_unauthorized` consults before_retry and stops on false without resending.
            local wire_stream = assert(LLM:wire("openai-chat"))
            local ep = function()
                return {
                    provider = "unauth_wire_prov",
                    url = COMPAT_TEST_URL,
                    auth = "bearer",
                    key = "k1",
                    on_unauthorized = function() return true end,
                }
            end
            LLM:register_provider({
                provider = "unauth_wire_prov",
                wire = "openai-chat",
                no_key = true,
                endpoint = ep,
                stream = function(req, sink)
                    return wire_stream(ep, req, sink)
                end,
                models = { { model_id = "m1", name = "M1", max_output = 4096, context_window = 128000 } },
            })
            local m_unauth = assert(LLM:resolve("unauth_wire_prov/m1"))
            local unauth_calls = 0
            local r_unauth_stop = LLM:stream({
                model = m_unauth,
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end, {
                before_retry = function()
                    unauth_calls = unauth_calls + 1
                    return false
                end,
            })
            assert(unauth_calls == 1, "on_unauthorized must call before_retry once, got " .. unauth_calls)
            assert(r_unauth_stop.error_kind == "persist", "false before_retry on on_unauthorized must fail as persist: " .. mare.json.encode(r_unauth_stop))
            return true
            "#,
        )
        .await;
        assert!(ok);
        assert_eq!(server.count("/anthropic"), 4, "expected 4 anthropic calls (tool reuse retry + follow-up + stopped spec.retry)");
        assert_eq!(server.count("/compat"), 1, "false before_retry must block on_unauthorized resend");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unfiltered_prepare_fallback_and_new_table_cancel_and_strict_control_contracts() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        // Reply-cap + fallback stop route & hanging fallback route for cancel test.
        server.route(
            "/compat",
            vec![
                Resp::sse(fixture("openai-compat.sse")),
                Resp::sse(fixture("openai-compat.sse")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": ["unfiltered_fb/m2"],
                "plugins": { "llm": { "retries": 1, "retry_base_ms": 1 } },
            }),
        )
        .await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local tools_svc = C.cordis:get("tools")
            local kept_runs = 0
            tools_svc:register("fb_kept", {
                description = "kept for fallback",
                parameters = { type = "object", properties = {} },
                side_effect = "read",
                idempotent = true,
                execute = function()
                    kept_runs = kept_runs + 1
                    return { content = "fb-ok" }
                end,
            })
            local defs = {}
            for _, d in ipairs(tools_svc:definitions()) do
                if d.name == "fb_kept" then defs[#defs + 1] = d end
            end

            -- 1. Primary narrows tools to {}, fails quota; `prepare_fallback` returns a new table
            -- WITHOUT manually calling tools_selected; fallback provider emits NO tools_selected;
            -- LLM must reset active bindings to fallback `r2.tools` so `fb_kept` executes!
            LLM:register_provider({
                provider = "filtered_prim",
                is_configured = function() return true end,
                models = { { model_id = "m1", name = "M1", max_output = 4096, min_output_tokens = 100, context_window = 128000 } },
                stream = function(req, sink)
                    sink({ type = "tools_selected", names = {} })
                    error({ message = "429 quota", kind = "quota", retryable = false, _classified = true })
                end,
            })
            LLM:register_provider({
                provider = "unfiltered_fb",
                is_configured = function() return true end,
                models = { { model_id = "m2", name = "M2", max_output = 4096, context_window = 128000 } },
                stream = function(req, sink)
                    -- Deliberately emit NO tools_selected and NO cancel check first: return a usage & stop.
                    return {
                        role = "assistant",
                        stop_reason = "stop",
                        usage = { input = 3, output = 2 },
                        content = { { type = "text", text = "fb" } },
                    }
                end,
            })

            local base_b, wire_b = tools_svc:bind_declarations(defs)
            local active_b = base_b
            local seen_selected = {}
            local reused_fb_table
            local sess = C.cordis:get("session")
            local info = assert(sess:info())
            local usages = {}
            C.cordis:on("llm/usage", function(u) usages[#usages + 1] = u end)

            local outer_tok = mare.task.token()
            local res1 = LLM:stream({
                model = assert(LLM:resolve("filtered_prim/m1")),
                purpose = "side",
                cancel = outer_tok,
                tools = wire_b,
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end, {
                tools_selected = function(names)
                    seen_selected[#seen_selected + 1] = names
                    local keep = {}
                    for _, n in ipairs(names) do keep[n] = true end
                    local next_b = {}
                    for n, b in pairs(base_b) do if keep[n] then next_b[n] = b end end
                    active_b = next_b
                end,
                prepare_fallback = function(fb_req)
                    reused_fb_table = {
                        model = fb_req.model,
                        tools = fb_req.tools,
                        messages = fb_req.messages,
                    }
                    return reused_fb_table
                end,
            })
            assert(res1.stop_reason == "stop", tostring(res1.error))
            assert(reused_fb_table.cancel == nil, "prepare_fallback returned table must never be mutated with call-owned cancel")
            assert(#seen_selected == 2 and #seen_selected[1] == 0 and seen_selected[2][1] == "fb_kept",
                "prepare_fallback must reset narrowed tool bindings automatically when fallback emits no tools_selected")
            local exec_ok = tools_svc:execute({ id = "ex1", name = "fb_kept", arguments = {} }, { declarations = active_b })
            assert(not exec_ok.is_error and kept_runs == 1, "active_b must execute fb_kept after unfiltered prepare_fallback")
            assert(#usages == 1 and usages[1].session_id == info.session_id, "first call must have session attribution")

            -- 2. Reusing `reused_fb_table` for an independent direct agent call (no side_usage_meta leak)
            -- must NOT inherit Call 1's side session/leaf attribution or stale cancel token!
            reused_fb_table.purpose = "agent"
            local res2 = LLM:stream(reused_fb_table, function() end)
            assert(res2.stop_reason == "stop", tostring(res2.error))
            assert(reused_fb_table.cancel == nil, "reused fallback table must remain clean across calls")
            assert(#usages == 2 and usages[2].session_id == nil and usages[2].leaf_entry_id == nil,
                "reused fallback table must NOT retain Call 1 side usage metadata")

            -- 3. Cancelling outer token cancels fallback attempt even when `prepare_fallback` returned
            -- a brand-new table without `cancel`!
            local cancel_observed = false
            LLM:register_provider({
                provider = "unfiltered_fb",
                replace = true,
                is_configured = function() return true end,
                models = { { model_id = "m2", name = "M2", max_output = 4096, context_window = 128000 } },
                stream = function(req)
                    outer_tok:cancel()
                    cancel_observed = (req.cancel ~= nil and req.cancel:is_cancelled() == true)
                    error({ message = "aborted", kind = "aborted", aborted = true, _classified = true })
                end,
            })
            local tok3 = mare.task.token()
            local res3 = LLM:stream({
                model = assert(LLM:resolve("filtered_prim/m1")),
                purpose = "side",
                cancel = tok3,
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end, {
                prepare_fallback = function(fb_req)
                    -- Swap tok3 so cancellation happens inside stream after prepare_fallback returns new table.
                    outer_tok = tok3
                    return { model = fb_req.model, messages = fb_req.messages }
                end,
            })
            assert(cancel_observed, "new table from prepare_fallback must carry call-owned cancel child token")
            assert(res3.stop_reason == "aborted", "cancelled fallback must surface aborted: " .. mare.json.encode(res3))

            -- 4. Strict contracts: `before_retry` returning nil stops retry & fallback (persist);
            -- `prepare_fallback` returning non-table raises a contract error.
            local fb_ran = false
            LLM:register_provider({
                provider = "unfiltered_fb",
                replace = true,
                is_configured = function() return true end,
                models = { { model_id = "m2", name = "M2", max_output = 4096, context_window = 128000 } },
                stream = function()
                    fb_ran = true
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "x" } } }
                end,
            })
            LLM:register_provider({
                provider = "cap_prim",
                is_configured = function() return true end,
                models = { { model_id = "m1", name = "M1", max_output = 4096, min_output_tokens = 100, context_window = 128000 } },
                stream = function()
                    error({ message = "too long", kind = "context_overflow", reply_left = 200, _classified = true })
                end,
            })
            local r_nil_retry = LLM:stream({
                model = assert(LLM:resolve("cap_prim/m1")),
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end, {
                before_retry = function() return nil end,
            })
            assert(r_nil_retry.error_kind == "persist", "before_retry returning nil must fail as persist: " .. mare.json.encode(r_nil_retry))
            assert(not fb_ran, "reply-cap before_retry failure must also stop fallback")

            local ok_bad_fb, err_bad_fb = pcall(LLM.stream, LLM, {
                model = assert(LLM:resolve("filtered_prim/m1")),
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end, {
                prepare_fallback = function() return nil end,
            })
            assert(not ok_bad_fb and tostring(err_bad_fb):find("prepare_fallback", 1, true) ~= nil,
                "prepare_fallback returning non-table must error cleanly: " .. tostring(err_bad_fb))

            -- 5. Cancel arriving while async `prepare_fallback` is suspended aborts without dispatching fallback.
            local async_fb_dispatched = false
            LLM:register_provider({
                provider = "unfiltered_fb",
                replace = true,
                is_configured = function() return true end,
                models = { { model_id = "m2", name = "M2", max_output = 4096, context_window = 128000 } },
                stream = function()
                    async_fb_dispatched = true
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "unexpected" } } }
                end,
            })
            local tok_async_fb = mare.task.token()
            local fb_entered = mare.task.token()
            local fb_release = mare.task.token()
            local task_async_fb = mare.task.spawn(function()
                return LLM:stream({
                    model = assert(LLM:resolve("filtered_prim/m1")),
                    purpose = "side",
                    cancel = tok_async_fb,
                    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
                }, function() end, {
                    prepare_fallback = function(fb_req)
                        fb_entered:cancel()
                        fb_release:wait()
                        return { model = fb_req.model, messages = fb_req.messages }
                    end,
                })
            end)
            fb_entered:wait()
            tok_async_fb:cancel()
            fb_release:cancel()
            local res_async_fb = task_async_fb:wait()
            assert(not async_fb_dispatched, "cancelled async prepare_fallback must not dispatch fallback provider")
            assert(res_async_fb.stop_reason == "aborted",
                "cancelled async prepare_fallback must return aborted: " .. mare.json.encode(res_async_fb))

            -- 6. Parent `req.cancel` propagates to fallback `req.cancel` (child of replacement `prepared.cancel`)
            -- without mutating caller's `rep_tok`, AND cancelling `rep_tok` directly also cancels `req.cancel`.
            local rep_tok = mare.task.token()
            local parent_tok = mare.task.token()
            local rep_cancelled = false
            LLM:register_provider({
                provider = "unfiltered_fb",
                replace = true,
                is_configured = function() return true end,
                models = { { model_id = "m2", name = "M2", max_output = 4096, context_window = 128000 } },
                stream = function(req)
                    mare.task.spawn(function()
                        parent_tok:cancel()
                    end)
                    req.cancel:wait()
                    rep_cancelled = req.cancel:is_cancelled() and (not rep_tok:is_cancelled())
                    error({ message = "aborted", kind = "aborted", aborted = true, _classified = true })
                end,
            })
            local res_rep = LLM:stream({
                model = assert(LLM:resolve("filtered_prim/m1")),
                purpose = "side",
                cancel = parent_tok,
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end, {
                prepare_fallback = function(fb_req)
                    return { model = fb_req.model, messages = fb_req.messages, cancel = rep_tok }
                end,
            })
            assert(rep_cancelled, "parent req.cancel must propagate to fallback req.cancel without leaking onto rep_tok")
            assert(res_rep.stop_reason == "aborted",
                "cancelled fallback must return aborted: " .. mare.json.encode(res_rep))

            local rep_tok2 = mare.task.token()
            local parent_tok2 = mare.task.token()
            local rep2_cancelled = false
            LLM:register_provider({
                provider = "unfiltered_fb",
                replace = true,
                is_configured = function() return true end,
                models = { { model_id = "m2", name = "M2", max_output = 4096, context_window = 128000 } },
                stream = function(req)
                    mare.task.spawn(function()
                        rep_tok2:cancel()
                    end)
                    req.cancel:wait()
                    rep2_cancelled = req.cancel:is_cancelled() and rep_tok2:is_cancelled() and (not parent_tok2:is_cancelled())
                    error({ message = "aborted", kind = "aborted", aborted = true, _classified = true })
                end,
            })
            local res_rep2 = LLM:stream({
                model = assert(LLM:resolve("filtered_prim/m1")),
                purpose = "side",
                cancel = parent_tok2,
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end, {
                prepare_fallback = function(fb_req)
                    return { model = fb_req.model, messages = fb_req.messages, cancel = rep_tok2 }
                end,
            })
            assert(rep2_cancelled, "cancelling replacement cancel token directly must propagate to fallback req.cancel")
            assert(res_rep2.stop_reason == "aborted",
                "cancelled replacement fallback token must return aborted: " .. mare.json.encode(res_rep2))
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn fallback_replacement_cancel_token_cancelled_on_llm_plugin_unload() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": ["unfiltered_fb/m2"],
                "plugins": { "llm": { "retries": 0, "retry_base_ms": 1 } },
            }),
        )
        .await;
        expose(&h);
        let entered = std::rc::Rc::new(tokio::sync::Notify::new());
        let entered_lua = entered.clone();
        let wait_fn = mare_shared::lua::reg::test_sync_fn(h.lua(), move |_, ()| {
            entered_lua.notify_one();
            Ok(())
        })
        .unwrap();
        h.lua().globals().set("_test_notify_fb_entered", wait_fn).unwrap();
        let bg = h
            .lua()
            .load(
                r#"
                mare._unload_fb_rep_cancelled = false
                LLM:register_provider({
                    provider = "filtered_prim",
                    is_configured = function() return true end,
                    models = { { model_id = "m1", name = "M1", max_output = 4096, min_output_tokens = 100, context_window = 128000 } },
                    stream = function()
                        error({ message = "429 quota", kind = "quota", retryable = false, _classified = true })
                    end,
                })
                local rep_tok = mare.task.token()
                LLM:register_provider({
                    provider = "unfiltered_fb",
                    is_configured = function() return true end,
                    models = { { model_id = "m2", name = "M2", max_output = 4096, context_window = 128000 } },
                    stream = function(req)
                        _test_notify_fb_entered()
                        req.cancel:wait()
                        mare._unload_fb_rep_cancelled = rep_tok:is_cancelled()
                        error({ message = "aborted", kind = "aborted", aborted = true, _classified = true })
                    end,
                })
                mare._unload_fb_task = mare.task.spawn(function()
                    return LLM:stream({
                        model = assert(LLM:resolve("filtered_prim/m1")),
                        purpose = "side",
                        cancel = mare.task.token(),
                        messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
                    }, function() end, {
                        prepare_fallback = function(fb_req)
                            return { model = fb_req.model, messages = fb_req.messages, cancel = rep_tok }
                        end,
                    })
                end)
                "#,
            )
            .exec_async()
            .await;
        bg.unwrap();
        entered.notified().await;
        crate::common::unload_plugin(&h.kernel, "llm").await;
        let rep_cancelled: bool = eval(&h, "local r = mare._unload_fb_task:wait(); return mare._unload_fb_rep_cancelled == true and r.stop_reason == 'aborted'").await;
        assert!(rep_cancelled, "unloading llm plugin must cancel replacement fallback cancel token via effect dispose");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn prepare_fallback_preserves_constrained_requests_without_reapplying_constraints() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": ["unfiltered_fb/m2"],
                "plugins": { "llm": { "retries": 0, "retry_base_ms": 1 } },
            }),
        )
        .await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local tools_svc = C.cordis:get("tools")
            tools_svc:register("kept_tool", {
                description = "kept by initial constraint",
                parameters = { type = "object", properties = {} },
                side_effect = "read",
                idempotent = true,
                execute = function() return { content = "kept" } end,
            })
            tools_svc:register("other_tool", {
                description = "only returned if constrained twice",
                parameters = { type = "object", properties = {} },
                side_effect = "read",
                idempotent = true,
                execute = function() return { content = "other" } end,
            })

            local fb_constrain_calls = 0
            local remove_constraint = LLM:constrain_tools(function(info)
                if info.model_ref == "unfiltered_fb/m2" then
                    fb_constrain_calls = fb_constrain_calls + 1
                    if fb_constrain_calls == 1 then
                        return { "kept_tool" }
                    end
                    return { "other_tool" }
                end
                return nil
            end)

            LLM:register_provider({
                provider = "filtered_prim",
                is_configured = function() return true end,
                models = { { model_id = "m1", name = "M1", max_output = 4096, min_output_tokens = 100, context_window = 128000 } },
                stream = function()
                    error({ message = "429 quota", kind = "quota", retryable = false, _classified = true })
                end,
            })
            local sent_names = {}
            LLM:register_provider({
                provider = "unfiltered_fb",
                is_configured = function() return true end,
                models = { { model_id = "m2", name = "M2", max_output = 4096, context_window = 128000 } },
                stream = function(req)
                    sent_names = {}
                    for _, t in ipairs(req.tools or {}) do
                        sent_names[#sent_names + 1] = t.name
                    end
                    return {
                        role = "assistant",
                        stop_reason = "stop",
                        content = { { type = "text", text = "ok" } },
                    }
                end,
            })

            local all_defs = {}
            for _, d in ipairs(tools_svc:definitions()) do
                if d.name == "kept_tool" or d.name == "other_tool" then
                    all_defs[#all_defs + 1] = d
                end
            end

            local prepared_ref
            local bound_names = {}
            local res = LLM:stream({
                model = assert(LLM:resolve("filtered_prim/m1")),
                tools = all_defs,
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end, {
                prepare_fallback = function(fb_req)
                    local constrained = LLM:constrain_request({
                        model = fb_req.model,
                        tools = all_defs,
                        messages = fb_req.messages,
                    })
                    local bound_base, wire = tools_svc:bind_declarations(constrained.tools)
                    bound_names = {}
                    for name, _ in pairs(bound_base) do
                        bound_names[#bound_names + 1] = name
                    end
                    constrained.tools = wire
                    prepared_ref = constrained
                    return constrained
                end,
            })
            remove_constraint()
            assert(res.stop_reason == "stop", tostring(res.error))
            assert(fb_constrain_calls == 1, "fallback constraint must run exactly once, got " .. tostring(fb_constrain_calls))
            assert(#bound_names == 1 and bound_names[1] == "kept_tool", "caller binding mismatch")
            assert(#sent_names == 1 and sent_names[1] == "kept_tool",
                "stream_one re-ran constrain_tools on already-constrained prepare_fallback table: " .. mare.json.encode(sent_names))
            assert(prepared_ref and prepared_ref.cancel == nil, "prepared fallback table must remain unmutated")
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}
