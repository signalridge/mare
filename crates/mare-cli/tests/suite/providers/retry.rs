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
        // the server asks for 100s; clamping to the cap would only hit the limit again (pi
        // provider-retry.ts:41-50): fail at once and say why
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

// ---- SPEC §8.1 part one: provider and streaming boundary cases ---------------------------------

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
        // Google a finishReason; anything less is a cut stream (pi utils/retry.ts, Codex error.rs)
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
            ("deepseek/deepseek-reasoner", "/compat", 0),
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
        let seen = h.lua().create_function(move |_, ()| Ok(seen())).unwrap();
        h.lua().globals().set("SEEN", seen).unwrap();
        let v: mlua::Value = h
            .lua()
            .load(r#"
local m = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
local tok = mare.task.token()
mare.task.spawn(function()
  while SEEN() < 1 do mare.task.sleep(10) end
  mare.task.sleep(100)
  tok:cancel()
end)
return LLM:stream(nil, { model = m, cancel = tok, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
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
        assert_fixture_message("compat", &stream(&h, "deepseek/deepseek-reasoner").await, 0);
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
        let msg = stream(&h, "deepseek/deepseek-reasoner").await;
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
        assert_fixture_message("compat", &stream(&h, "deepseek/deepseek-reasoner").await, 0);
        assert_eq!(server.count("/compat"), 2, "an empty answer is retried");
        let msg = stream(&h, "deepseek/deepseek-reasoner").await;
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
        exec(&h, r#"DELAYS = {}; mare.on("llm/retry", function(e) DELAYS[#DELAYS + 1] = e.delay_ms end)"#).await;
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
        assert_fixture_message("compat", &stream(&h, "deepseek/deepseek-reasoner").await, 0);
        assert_eq!(server.count("/compat"), 2);
        h.shutdown().await;
    })
    .await
}

/// Retryable status codes found in error text match as whole words only (pi #11057): not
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
  local _, retry = LLM:classify(nil, { message = m })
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
        assert_fixture_message("compat", &stream(&h, "deepseek/deepseek-reasoner").await, 0);
        assert_eq!(server.count("/compat"), 2);
        h.shutdown().await;
    })
    .await
}

/// A compatible endpoint that ends the stream with `finish_reason: "network_error"` failed in
/// transit: retried (pi openai-completions.ts:1579), and the partial text isn't kept twice.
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
        let msg = stream(&h, "deepseek/deepseek-reasoner").await;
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

/// SPEC §8.1 / §3.6 (jcode RetryRollback, dsh transport-recovery.spec.ts:192-215): the text a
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
                       C:on("llm/retry", function(ev) seen[#seen + 1] = "retry reset=" .. tostring(ev.reset) end)
                       local m = assert(LLM:resolve(nil, "{model}"))
                       local msg = LLM:stream(nil, {{ model = m, system = "S",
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
