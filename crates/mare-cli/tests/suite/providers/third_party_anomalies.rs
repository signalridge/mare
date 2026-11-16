//! Replay tests for third-party anomaly & edge-case fixtures (TEST-DATA Part A).
//!
//! Covers Anthropic, OpenAI Responses, Google Gemini, and OpenAI-compat (xAI) edge cases
//! ported from `vercel/ai`, `yetone/magpie`, `earendil-works/pi-mono`, `can1357/oh-my-pi`,
//! and `openai/codex`.

use super::*;

fn third_party_fixture(rel: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/third_party").join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn chunks_to_sse(raw: &str, with_done: bool) -> String {
    let mut out = String::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            out.push_str("data: ");
            out.push_str(trimmed);
            out.push_str("\n\n");
        }
    }
    if with_done {
        out.push_str("data: [DONE]\n\n");
    }
    out
}

/// Ref: `vercel/ai` `packages/anthropic/src/__fixtures__/anthropic-refusal.chunks.txt` and
/// `packages/anthropic/src/__fixtures__/anthropic-fallback.chunks.txt`.
#[tokio::test]
async fn vercel_ai_anthropic_refusal_and_fallback_fixtures() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/anthropic",
            vec![
                Resp::sse(chunks_to_sse(&third_party_fixture("vercel-ai/anthropic-refusal.chunks.txt"), false)),
                Resp::sse(chunks_to_sse(&third_party_fixture("vercel-ai/anthropic-fallback.chunks.txt"), false)),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let refusal = ask(&h, "anthropic/claude-sonnet-5-5").await;
        // Note: mare maps Anthropic `stop_reason: "refusal"` to `stop_reason: "filtered"`
        // with a generic refusal error message (upstream pi/vercel-ai preserve `stop_details.explanation`).
        assert_eq!(refusal["stop_reason"], "filtered", "{refusal}");
        assert!(
            refusal["error"].as_str().is_some_and(|e| e.contains("refusal")),
            "expected refusal in error: {refusal}"
        );

        let fallback = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(fallback["stop_reason"], "stop", "{fallback}");
        assert_eq!(
            text_of(&fallback),
            "The printing press was invented by Johannes Gutenberg around 1440.",
            "{fallback}"
        );
        assert_eq!(fallback["usage"]["input"], 412, "{fallback}");
        assert_eq!(fallback["usage"]["output"], 264, "{fallback}");

        h.shutdown().await;
    })
    .await
}

/// Ref: `vercel/ai` `packages/google/src/__fixtures__/google-429-retry-info.json` and
/// `packages/google/src/__fixtures__/google-stream-no-args-tool-call.chunks.txt`.
#[tokio::test]
async fn vercel_ai_google_429_and_no_args_tool_call_fixtures() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let err_429 = third_party_fixture("vercel-ai/google-429-retry-info.json");
        let stream_no_args =
            chunks_to_sse(&third_party_fixture("vercel-ai/google-stream-no-args-tool-call.chunks.txt"), false);
        server.route("/google", vec![Resp::status(429, &err_429), Resp::sse(stream_no_args)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let quota = ask(&h, "google/gemini-2.5-pro").await;
        assert_eq!(quota["stop_reason"], "error", "{quota}");
        assert_eq!(quota["error_kind"], "quota", "{quota}");
        assert!(quota["error"].as_str().is_some_and(|e| e.contains("quota")), "expected quota message: {quota}");

        let msg = ask(&h, "google/gemini-2.5-pro").await;
        assert_eq!(msg["stop_reason"], "tool_use", "{msg}");
        let content = msg["content"].as_array().unwrap();
        let thinking = content.iter().find(|b| b["type"] == "thinking").expect("thinking block");
        assert!(thinking["text"].as_str().unwrap().contains("Processing User Requests"), "{thinking}");
        let calls: Vec<&Value> = content.iter().filter(|b| b["type"] == "tool_call").collect();
        assert_eq!(calls.len(), 4, "expected read_theme + 3x read_screen: {calls:?}");
        assert_eq!(calls[0]["name"], "read_theme");
        assert_eq!(calls[1]["name"], "read_screen");
        assert_eq!(calls[1]["arguments"]["id"], "A");
        assert_eq!(calls[2]["arguments"]["id"], "B");
        assert_eq!(calls[3]["arguments"]["id"], "C");
        assert_eq!(msg["usage"]["input"], 249, "{msg}");
        assert_eq!(msg["usage"]["reasoning"], 183, "{msg}");

        h.shutdown().await;
    })
    .await
}

/// Ref: `vercel/ai` `packages/google/src/__fixtures__/google-stream-no-args-tool-call.chunks.txt`.
#[tokio::test]
#[ignore = "BUG: Gemini no-arg functionCall currently yields arguments=null instead of {}"]
async fn vercel_ai_google_no_args_tool_call_empty_object_bug() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let stream_no_args =
            chunks_to_sse(&third_party_fixture("vercel-ai/google-stream-no-args-tool-call.chunks.txt"), false);
        server.route("/google", vec![Resp::sse(stream_no_args)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let msg = ask(&h, "google/gemini-2.5-pro").await;
        assert_eq!(msg["stop_reason"], "tool_use", "{msg}");
        let calls: Vec<&Value> =
            msg["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_call").collect();
        assert_eq!(calls[0]["name"], "read_theme");
        assert_eq!(calls[0]["arguments"], json!({}), "got {:?}", calls[0]["arguments"]);

        h.shutdown().await;
    })
    .await
}

/// Ref: `vercel/ai` `packages/openai/src/responses/__fixtures__/openai-error.1.chunks.txt`,
/// `openai-refusal.1.chunks.txt`, and `packages/xai/src/__fixtures__/xai-tool-call.chunks.txt`.
#[tokio::test]
async fn vercel_ai_openai_error_refusal_and_xai_tool_call_fixtures() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let openai_err = chunks_to_sse(&third_party_fixture("vercel-ai/openai-error.1.chunks.txt"), false);
        let openai_refusal = chunks_to_sse(&third_party_fixture("vercel-ai/openai-refusal.1.chunks.txt"), false);
        let xai_tool = chunks_to_sse(&third_party_fixture("vercel-ai/xai-tool-call.chunks.txt"), true);
        server.route("/openai", vec![Resp::sse(openai_err), Resp::sse(openai_refusal)]);
        server.route("/xai", vec![Resp::sse(xai_tool)]);
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "llm": { "retries": 0 },
                    "provider-openai-compat": {
                        "endpoints": {
                            "xai": {
                                "base_url": format!("{}/xai", server.base),
                                "no_key": true,
                                "models": [{ "id": "grok-3-mini", "reasoning": true }]
                            }
                        }
                    }
                }
            }),
        )
        .await;

        let err = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(err["stop_reason"], "error", "{err}");
        assert!(
            err["error"].as_str().is_some_and(|e| e.contains("insufficient_quota") || e.contains("quota")),
            "{err}"
        );

        let refusal = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(refusal["stop_reason"], "stop", "{refusal}");
        assert_eq!(refusal["usage"]["input"], 55, "{refusal}");
        assert_eq!(refusal["usage"]["output"], 13, "{refusal}");

        let xai = ask(&h, "xai/grok-3-mini").await;
        assert_eq!(xai["stop_reason"], "tool_use", "{xai}");
        let content = xai["content"].as_array().unwrap();
        let thinking = content.iter().find(|b| b["type"] == "thinking").expect("thinking");
        assert_eq!(thinking["text"], "First, the user is");
        let call = content.iter().find(|b| b["type"] == "tool_call").expect("tool_call");
        assert_eq!(call["name"], "weather");
        assert_eq!(call["arguments"]["location"], "San Francisco");
        assert_eq!(xai["usage"]["input"], 1, "291 prompt - 290 cached_tokens = 1: {xai}");
        assert_eq!(xai["usage"]["cache_read"], 290, "{xai}");

        h.shutdown().await;
    })
    .await
}

/// Ref: `yetone/magpie` `internal/gateway/translate_severed_test.go:48-56` and
/// `earendil-works/pi-mono` `packages/ai/test/anthropic-sse-parsing.test.ts:638-735`.
#[tokio::test]
async fn magpie_severed_and_pi_mono_anthropic_edge_fixtures() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/anthropic",
            vec![
                Resp::sse(third_party_fixture("magpie/anthropic_severed_upstream.sse")),
                Resp::sse(third_party_fixture("pi-mono/anthropic-message-delta-no-usage.sse")),
                Resp::sse(third_party_fixture("pi-mono/anthropic-unknown-post-stop.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let severed = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(severed["stop_reason"], "error", "severed stream without message_delta must error: {severed}");
        assert_eq!(text_of(&severed), "hel", "partial text before disconnect preserved: {severed}");

        let no_usage = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(no_usage["stop_reason"], "stop", "{no_usage}");
        assert_eq!(text_of(&no_usage), "Hello");
        assert_eq!(no_usage["usage"]["input"], 12, "message_start usage preserved: {no_usage}");

        let post_stop = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(post_stop["stop_reason"], "stop", "{post_stop}");
        assert_eq!(text_of(&post_stop), "Hello");
        assert_eq!(post_stop["usage"]["output"], 5, "{post_stop}");

        h.shutdown().await;
    })
    .await
}

/// Ref: `earendil-works/pi-mono` `packages/ai/test/anthropic-sse-parsing.test.ts:638-670`.
#[tokio::test]
#[ignore = "BUG: Anthropic stop_reason=sensitive is currently mapped to retryable server error instead of non-retryable refusal"]
async fn pi_mono_anthropic_sensitive_stop_bug() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(third_party_fixture("pi-mono/anthropic-sensitive-stop.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let sensitive = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(sensitive["error_kind"], "server", "must not map sensitive stop to retryable server: {sensitive}");
        assert!(
            sensitive["stop_reason"] == "filtered" || sensitive["error_kind"] == "refusal",
            "expected non-retryable refusal/filtered for stop_reason=sensitive: {sensitive}"
        );
        assert!(
            sensitive["error"].as_str().is_some_and(|e| e.contains("sensitive") || e.contains("refusal")),
            "expected sensitive/refusal in error: {sensitive}"
        );

        h.shutdown().await;
    })
    .await
}

/// Ref: `can1357/oh-my-pi` `packages/ai/test/anthropic-stream-envelope.test.ts:1093-1117,1219-1245,1617-1727`.
#[tokio::test]
async fn oh_my_pi_anthropic_stream_envelope_fixtures() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/anthropic",
            vec![
                Resp::sse(third_party_fixture("oh-my-pi/anthropic-mid-stream-transient-error.sse")),
                Resp::sse(third_party_fixture("oh-my-pi/anthropic-mid-stream-deterministic-error.sse")),
                Resp::sse(third_party_fixture("oh-my-pi/anthropic-preamble-ping-unknown.sse")),
                Resp::sse(third_party_fixture("oh-my-pi/anthropic-missing-message-stop.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let transient = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(transient["stop_reason"], "error", "{transient}");
        assert_eq!(text_of(&transient), "Here is the first half", "{transient}");
        assert!(transient["error"].as_str().is_some_and(|e| e.contains("upstream stream truncated")), "{transient}");

        let det = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(det["stop_reason"], "error", "{det}");
        assert!(det["error"].as_str().is_some_and(|e| e.contains("prompt is too long")), "{det}");

        let preamble = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(preamble["stop_reason"], "stop", "{preamble}");
        assert_eq!(text_of(&preamble), "ok", "{preamble}");

        let no_stop = ask(&h, "anthropic/claude-sonnet-5-5").await;
        // Note: mare requires `message_stop` on Anthropic SSE; closing after `message_delta`
        // without `message_stop` produces `stream_closed` + `interrupted: true` while keeping partial text.
        assert_eq!(no_stop["stop_reason"], "error", "{no_stop}");
        assert_eq!(no_stop["error_kind"], "stream_closed", "{no_stop}");
        assert_eq!(no_stop["interrupted"], true, "{no_stop}");
        assert_eq!(text_of(&no_stop), "partial", "{no_stop}");

        h.shutdown().await;
    })
    .await
}

/// Ref: `earendil-works/pi-mono` `packages/ai/test/openai-responses-usage-limit.test.ts:40-67` and
/// `openai/codex` `codex-rs/codex-api/src/sse/responses_error_tests.rs:62-99,177-224` &
/// `codex-rs/codex-api/src/sse/responses.rs:1456-1472`.
#[tokio::test]
async fn pi_mono_and_codex_openai_responses_error_fixtures() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/openai",
            vec![
                Resp::status(429, third_party_fixture("pi-mono/openai-responses-usage-limit-429.json")),
                Resp::sse(third_party_fixture("pi-mono/openai-responses-usage-limit-failed.sse")),
                Resp::sse(third_party_fixture("codex/responses-failed-retry-after.sse")),
                Resp::sse(third_party_fixture("codex/responses-failed-server-overloaded.sse")),
                Resp::sse(third_party_fixture("codex/responses-incomplete-partial-output.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let err_429 = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(err_429["stop_reason"], "error", "{err_429}");
        assert_eq!(err_429["error_kind"], "rate_limit", "{err_429}");
        assert!(err_429["error"].as_str().is_some_and(|e| e.contains("Usage limit reached.")), "{err_429}");

        let err_failed = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(err_failed["stop_reason"], "error", "{err_failed}");
        assert!(err_failed["error"].as_str().is_some_and(|e| e.contains("Usage limit reached.")), "{err_failed}");

        let retry_msg = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(retry_msg["stop_reason"], "error", "{retry_msg}");
        assert_eq!(retry_msg["error_kind"], "rate_limit", "{retry_msg}");

        let overloaded = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(overloaded["stop_reason"], "error", "{overloaded}");
        assert!(overloaded["error"].as_str().is_some_and(|e| e.contains("Server is overloaded.")), "{overloaded}");

        let incomplete = ask(&h, "openai/gpt-6.1-terra").await;
        // Non-max_output_tokens `response.incomplete` (`reason: "invalid_recipient"`) maps to
        // `stop_reason: "error"`, `error_kind: "fatal"`.
        assert_eq!(incomplete["stop_reason"], "error", "{incomplete}");
        assert_eq!(incomplete["error_kind"], "fatal", "{incomplete}");
        assert!(incomplete["error"].as_str().is_some_and(|e| e.contains("invalid_recipient")), "{incomplete}");

        h.shutdown().await;
    })
    .await
}

/// Ref: `openai/codex` `codex-rs/codex-api/src/sse/responses_error_tests.rs:62-99`.
#[tokio::test]
#[ignore = "BUG: Codex responses failed model_not_found currently loses code and maps to generic response failed"]
async fn codex_responses_failed_model_not_found_bug() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/openai", vec![Resp::sse(third_party_fixture("codex/responses-failed-model-not-found.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let not_found = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(not_found["stop_reason"], "error", "{not_found}");
        assert_eq!(not_found["error_kind"], "model_not_found", "{not_found}");
        assert!(
            not_found["error"].as_str().is_some_and(|e| e.contains("model_not_found")),
            "expected preserved model_not_found code in error: {not_found}"
        );

        h.shutdown().await;
    })
    .await
}
