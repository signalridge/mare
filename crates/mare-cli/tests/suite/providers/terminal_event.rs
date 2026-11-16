//! A stream ends at its terminal event, not at the connection's EOF (provider corpus P0 #1;
//! pi-mono packages/ai/test/openai-codex-stream.test.ts:263, its incomplete variant :379).
//! A server or proxy may keep the response open after the last event; waiting for EOF then
//! turns a finished answer into an idle-watchdog failure and a second, billed request.

use super::*;
use std::time::Duration;

/// Each wire with an explicit terminator — Responses `response.completed`, Anthropic
/// `message_stop`, Chat Completions `[DONE]` — gets its complete fixture stream, after which the server keeps the connection
/// open (no EOF) far beyond the test's bound. The message must come back complete from that one
/// request, without a retry. The 5 s bound only detects the hang; a correct parser returns as
/// soon as it reads the terminal event. All wires run before the verdict, which names each
/// one that hung. Google is left out: its stream has no terminator besides EOF (a proxy may send
/// usage after the `finishReason` chunk), so when it may stop reading is a design question, not
/// this defect.
#[tokio::test]
#[ignore = "known: PROV-EOF"]
async fn a_complete_stream_ends_at_its_terminal_event_while_the_connection_stays_open() {
    let mut hung = Vec::new();
    for (wire, route, file, model, cache_write) in [
        ("responses", "/openai", "openai-responses.sse", "openai/gpt-6.1-terra", 0),
        ("anthropic", "/anthropic", "anthropic.sse", "anthropic/claude-sonnet-5-5", 5),
        ("compat", "/compat", "openai-compat.sse", "deepseek/deepseek-reasoner", 0),
    ] {
        local(async {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let body = fixture(file);
            // wire_server: b — every byte of a complete stream, then the connection stays open
            server.route(route, vec![Resp::sse(body.clone()).stall(body.len(), 600_000), Resp::sse(body)]);
            let h =
                provider_host(&mut env, &server, json!({ "plugins": { "provider-openai": { "transport": "http" } } }))
                    .await;
            match tokio::time::timeout(Duration::from_secs(5), stream(&h, model)).await {
                Ok(msg) => {
                    assert_fixture_message(wire, &msg, cache_write);
                    assert_eq!(server.count(route), 1, "{wire}: the finished stream was requested again");
                }
                Err(_) => hung.push(wire),
            }
            h.shutdown().await;
        })
        .await;
    }
    assert!(hung.is_empty(), "the message did not end at its terminal event (still waiting for EOF) on: {hung:?}");
}
