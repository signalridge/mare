//! Public opencode recordings, replayed as cassettes (cassette v1, unchanged) through the real
//! provider plugins: `tests/fixtures/cassettes/opencode/` (anomalyco/opencode@0e447fc,
//! `packages/ai/test/fixtures/recordings/`, MIT; provenance and selection in its SOURCES.md).
//!
//! Response-only replay: the recorded requests are opencode's serialization, not mare's. Every
//! interaction of a cassette is one model call, decoded on its own. The expected values were read
//! from the raw response bodies (not from mare's output), in mare's usage convention: `input` is
//! the prompt minus cached and cache-written tokens, `output` includes reasoning (Gemini: candidates
//! plus thoughts), cache reads and writes separate.

use super::*;
use crate::common::cassette::{Cassette, MatchMode};

fn opencode(rel: &str) -> Cassette {
    Cassette::load(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cassettes/opencode").join(rel),
    )
}

#[derive(Clone, Copy)]
enum Wire {
    Responses,
    Anthropic,
    Chat,
    Gemini,
}

impl Wire {
    /// The route `provider_host` gives the wire, and a model on it.
    fn route(self) -> (&'static str, &'static str) {
        match self {
            Self::Responses => ("/openai", "openai/gpt-6.1-terra"),
            Self::Anthropic => ("/anthropic", "anthropic/claude-sonnet-5-5"),
            Self::Chat => ("/compat", "deepseek/deepseek-chat"),
            Self::Gemini => ("/google", "google/gemini-2.5-pro"),
        }
    }
}

/// One interaction as it must decode.
struct Turn {
    text: &'static str,
    /// the thinking text's length in chars, when the wire carries reasoning text
    thinking: Option<usize>,
    /// (name, arguments) in order
    calls: Vec<(&'static str, Value)>,
    stop: &'static str,
    /// input, output, cache_read, cache_write
    usage: [i64; 4],
}

fn turn(text: &'static str, stop: &'static str, usage: [i64; 4]) -> Turn {
    Turn { text, thinking: None, calls: vec![], stop, usage }
}

fn paris(name: &'static str) -> Vec<(&'static str, Value)> {
    vec![(name, json!({ "city": "Paris" }))]
}

/// Every interaction of `rel`, one call each, on a host with `llm.retries = retries`; the
/// cassette must be used up exactly (no retry asked for more, nothing left over).
async fn decode(rel: &str, wire: Wire, retries: u32) -> Vec<Value> {
    let mut env = TestEnv::new().await;
    let server = MockServer::start().await;
    let cassette = opencode(rel);
    let n = cassette.interactions.len();
    let (prefix, model) = wire.route();
    let replay = server.cassette(prefix, cassette, MatchMode::ResponseOnly);
    let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": retries } } })).await;
    let mut out = vec![];
    for _ in 0..n {
        out.push(ask(&h, model).await);
    }
    h.shutdown().await;
    replay.assert_done();
    out
}

fn check(rel: &str, i: usize, msg: &Value, want: &Turn) {
    let at = format!("{rel} #{i}");
    assert_eq!(msg["stop_reason"], want.stop, "{at}: {msg}");
    assert_eq!(text_of(msg), want.text, "{at}: {msg}");
    let blocks = msg["content"].as_array().unwrap();
    let thinking: String =
        blocks.iter().filter(|b| b["type"] == "thinking").filter_map(|b| b["text"].as_str()).collect();
    match want.thinking {
        Some(len) => assert_eq!(thinking.chars().count(), len, "{at}: thinking {thinking:?}"),
        None => assert!(thinking.is_empty(), "{at}: no reasoning text on the wire, got {thinking:?}"),
    }
    let calls: Vec<(String, Value)> = blocks
        .iter()
        .filter(|b| b["type"] == "tool_call")
        .map(|b| (b["name"].as_str().unwrap_or_default().to_string(), b["arguments"].clone()))
        .collect();
    let expected: Vec<(String, Value)> = want.calls.iter().map(|(n, a)| (n.to_string(), a.clone())).collect();
    assert_eq!(calls, expected, "{at}: {msg}");
    let u = &msg["usage"];
    let got = [&u["input"], &u["output"], &u["cache_read"], &u["cache_write"]].map(|v| v.as_i64().unwrap_or(-1));
    assert_eq!(got, want.usage, "{at}: usage [input, output, cache_read, cache_write] {u}");
}

/// Text, reasoning, tool calls, stop reason and usage of each recorded interaction, wire by wire.
/// Cases (from the recordings): cache write then read (Anthropic, Responses), reasoning_content /
/// `reasoning` across tool loops (Z.ai, Groq gpt-oss, Cerebras), text and a tool call in one turn
/// (Z.ai), a whole tool call in one chunk (Mistral, Groq), content on the finish chunk (Mistral),
/// an indexed second argument chunk with no id and an empty name (Mistral-hosted GLM: "stop" with a
/// tool call is still a tool call — opencode mistral.recorded.test.ts:161), arguments on the finish
/// chunk and top-level `cached_tokens` (Together AI), usage in a trailing `choices: []` chunk with
/// arguments split mid-word (DigitalOcean), `\r\n\r\n` events, usage-only early chunks and a
/// thought signature on a trailing empty part (Vertex).
#[tokio::test]
async fn opencode_cassettes_decode_text_reasoning_tool_calls_and_usage() {
    local(async {
        let cases: Vec<(&str, Wire, Vec<Turn>)> = vec![
            (
                "anthropic-messages-cache/writes-then-reads-cache-control-on-identical-second-call.json",
                Wire::Anthropic,
                vec![turn("Hi.", "stop", [9, 5, 0, 5752]), turn("Hi.", "stop", [9, 5, 5752, 0])],
            ),
            (
                "openai-responses-cache/reports-cached-tokens-on-identical-second-call.json",
                Wire::Responses,
                vec![turn("Hi.", "stop", [4765, 3, 0, 0]), turn("Hi.", "stop", [157, 3, 4608, 0])],
            ),
            (
                "zai-chat/glm-5-3-preserves-reasoning-through-a-tool-loop-and-follow-up.json",
                Wire::Chat,
                vec![
                    Turn {
                        text: "The total cost is 219 × $173 = $38,787... let me recalculate: 219 × 173 = $37,887, which is under the $38,000 budget. It's affordable, so I'll check the Paris weather now.",
                        thinking: Some(67),
                        calls: paris("get_weather"),
                        stop: "tool_use",
                        usage: [222, 96, 0, 0],
                    },
                    turn("It's currently sunny and 18°C in Paris.", "stop", [333, 13, 0, 0]),
                    turn("18°C", "stop", [361, 4, 0, 0]),
                ],
            ),
            (
                "groq-chat/replays-gpt-oss-reasoning-through-a-tool-loop.json",
                Wire::Chat,
                vec![
                    Turn { text: "", thinking: Some(63), calls: paris("lookup_weather"), stop: "tool_use", usage: [169, 37, 0, 0] },
                    turn("Paris is sunny with a temperature of 18°C.", "stop", [224, 15, 0, 0]),
                ],
            ),
            (
                "mistral-chat/drives-a-tool-loop.json",
                Wire::Chat,
                vec![
                    Turn { text: "", thinking: None, calls: paris("lookup_weather"), stop: "tool_use", usage: [120, 12, 0, 0] },
                    turn("The weather in Paris is currently sunny with a temperature of 18°C.", "stop", [67, 17, 0, 0]),
                ],
            ),
            (
                "mistral-chat-glm/streams-an-indexed-tool-call.json",
                Wire::Chat,
                vec![Turn { text: "", thinking: None, calls: paris("lookup_weather"), stop: "tool_use", usage: [171, 11, 0, 0] }],
            ),
            (
                "openai-compatible-chat/togetherai-streams-tool-call.json",
                Wire::Chat,
                vec![Turn { text: "", thinking: None, calls: paris("get_weather"), stop: "tool_use", usage: [194, 19, 0, 0] }],
            ),
            (
                "digitalocean-chat/haiku-continues-a-tool-call-with-cache-markers.json",
                Wire::Chat,
                vec![
                    Turn { text: "", thinking: None, calls: paris("get_weather"), stop: "tool_use", usage: [593, 54, 0, 0] },
                    turn("Paris is sunny.", "stop", [668, 7, 0, 0]),
                ],
            ),
            (
                "cerebras-chat/cerebras-gpt-oss-120b-tool-loop.json",
                Wire::Chat,
                vec![
                    Turn { text: "", thinking: Some(536), calls: paris("get_weather"), stop: "tool_use", usage: [150, 144, 0, 0] },
                    turn("Paris is sunny.", "stop", [64, 8, 128, 0]),
                ],
            ),
            (
                "google-vertex/continues-after-a-tool-result.json",
                Wire::Gemini,
                vec![turn("The weather in Paris is currently 18°C with light rain.", "stop", [59, 15, 0, 0])],
            ),
            ("google-vertex/streams-text.json", Wire::Gemini, vec![turn("Hello", "stop", [7, 278, 0, 0])]),
        ];
        for (rel, wire, turns) in cases {
            let got = decode(rel, wire, 0).await;
            assert_eq!(got.len(), turns.len(), "{rel}");
            for (i, (msg, want)) in got.iter().zip(&turns).enumerate() {
                check(rel, i, msg, want);
            }
        }
    })
    .await
}

/// A provider's error body reaches the caller as written, and a 4xx that is not a rate limit is not
/// retried even with retries left (the cassette has one interaction: a retry would find none).
/// Venice 404 `{"error": "<string>"}` (no type, no code), Vercel gateway 401 on `/v1/messages`
/// without Anthropic's error envelope (opencode vercel-native: not retryable), Moonshot 400
/// `invalid_request_error` for `tool_choice: "required"`.
#[tokio::test]
async fn opencode_cassettes_error_bodies_reach_the_caller_without_retry() {
    local(async {
        let cases = [
            (
                "venice-chat/surfaces-venice-model-errors.json",
                Wire::Chat,
                "Specified model not found: no-such-model-xyz. Did you mean: z-ai-glm-5-3, z-ai-glm-5-3-flash, z-ai-glm-5-turbo?",
            ),
            (
                "vercel-native/rejects-invalid-credentials-without-retryable-classification.json",
                Wire::Anthropic,
                "Authentication failed. Create an API key and set in AI_GATEWAY_API_KEY environment variable",
            ),
            (
                "moonshot-responses/k3-rejects-unsupported-tool-choice-required.json",
                Wire::Responses,
                r#"unsupported tool_choice value: "required""#,
            ),
        ];
        for (rel, wire, message) in cases {
            let got = decode(rel, wire, 2).await;
            let msg = &got[0];
            assert_eq!(msg["stop_reason"], "error", "{rel}: {msg}");
            assert!(msg["error"].as_str().is_some_and(|e| e.contains(message)), "{rel}: the provider's message is lost: {msg}");
        }
    })
    .await
}

/// terra review #4 (opencode http-recorder test/http.test.ts:50: a wrong request does not consume
/// an interaction): with request matching, a recorded request serves only the request it recorded.
/// mare's real request is captured first; replayed against itself it is served, and the same
/// request with only `model` changed is refused with the JSON path that differs, and nothing is
/// consumed.
#[tokio::test]
async fn request_matching_serves_only_the_recorded_request() {
    local(async {
        let rel = "openai-compatible-chat/togetherai-streams-tool-call.json";
        let (prefix, model) = Wire::Chat.route();
        // mare's own request for this call
        let sent = {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let replay = server.cassette(prefix, opencode(rel), MatchMode::ResponseOnly);
            let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;
            ask(&h, model).await;
            h.shutdown().await;
            replay.assert_done();
            server.requests().into_iter().find(|r| r.path.starts_with(prefix)).expect("a request")
        };
        let with_request = |body: &str| -> Cassette {
            let mut c = serde_json::to_value(opencode(rel)).unwrap();
            c["interactions"][0]["request"] =
                json!({ "method": "POST", "url": format!("https://example.test{}", sent.path), "body": body });
            serde_json::from_value(c).unwrap()
        };
        let mut wrong: Value = serde_json::from_str(&sent.body).unwrap();
        wrong["model"] = json!("some-other-model");
        for (cassette, served) in [(with_request(&sent.body), true), (with_request(&wrong.to_string()), false)] {
            assert_eq!(cassette.mode(), MatchMode::RequestAndResponse);
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let replay = server.cassette(prefix, cassette, MatchMode::RequestAndResponse);
            let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;
            let msg = ask(&h, model).await;
            h.shutdown().await;
            if served {
                assert_eq!(msg["stop_reason"], "tool_use", "{msg}");
                replay.assert_done();
            } else {
                assert_eq!(msg["stop_reason"], "error", "{msg}");
                let unmatched = replay.unmatched().join("\n");
                assert!(unmatched.contains("$.model"), "the miss names the differing field: {unmatched}");
            }
        }
    })
    .await
}
