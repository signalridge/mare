//! OpenAI Responses specifics: Codex headers, usage limits and incomplete responses.

use super::*;

#[tokio::test]
async fn openai_sends_codex_session_headers_and_replays_turn_state() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/openai",
            vec![
                Resp::sse(fixture("openai-responses.sse")).header("x-codex-turn-state", "ts-abc"),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        openai_call(&h).await.unwrap();
        openai_call(&h).await.unwrap();
        let reqs = server.requests();
        let first = &reqs[0];
        for name in ["session-id", "thread-id", "x-client-request-id"] {
            assert_eq!(first.header(name), Some("sess-1"), "{name}");
        }
        assert_eq!(first.header("session_id"), None, "the old underscore header is gone");
        assert_eq!(first.header("x-codex-turn-state"), None);
        assert_eq!(reqs[1].header("x-codex-turn-state"), Some("ts-abc"), "sticky routing token replayed");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn openai_usage_limit_is_fatal_and_names_the_reset() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let body =
            r#"{"error":{"type":"usage_limit_reached","plan_type":"plus","resets_at":1900000000,"message":"limit"}}"#;
        server.route("/openai", vec![Resp::status(429, body)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let err = openai_call(&h).await.unwrap_err();
        assert!(err.contains("usage limit reached") && err.contains("plus plan") && err.contains("resets at"), "{err}");
        assert_eq!(server.count("/openai"), 1, "a subscription limit must not be retried");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn openai_rate_limit_waits_the_time_named_in_the_message() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        // no retry-after header: the delay comes from the message (Codex try_parse_retry_after);
        // retry_base_ms is huge, so finishing fast proves the parsed 10ms was used
        let body =
            r#"{"error":{"code":"rate_limit_exceeded","message":"Rate limit reached. Please try again in 10ms."}}"#;
        server.route("/openai", vec![Resp::status(429, body), Resp::sse(fixture("openai-responses.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retry_base_ms": 60000 } } })).await;
        let t0 = std::time::Instant::now();
        openai_call(&h).await.unwrap();
        assert!(t0.elapsed() < std::time::Duration::from_secs(10), "retry ignored the delay in the message");
        assert_eq!(server.count("/openai"), 2);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn openai_incomplete_response_reports_its_reason() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sse = "event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"content_filter\"},\"usage\":{}}}\n\n";
        server.route("/openai", vec![Resp::sse(sse)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let err = openai_call(&h).await.unwrap_err();
        assert!(err.contains("content_filter"), "{err}");
        assert_eq!(server.count("/openai"), 1);
        h.shutdown().await;
    })
    .await
}
