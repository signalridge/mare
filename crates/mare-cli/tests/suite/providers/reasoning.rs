//! Reasoning: usage accounting, effort-scaled timeouts and replaying reasoning across tool-call turns.

use super::*;

/// Usage per provider: OpenRouter cache writes + reasoning, Kimi's top-level cached_tokens, input
/// clamped at 0 (pi parseChunkUsage); Anthropic message_delta cache fields override only when
/// present; Responses cache writes.
#[tokio::test]
async fn usage_reports_cache_writes_reasoning_and_never_negative_input() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let with_usage = |u: Value| compat_events(&[compat_text("ok"), compat_stop(), json!({"choices":[],"usage":u})]);
        server.route(
            "/compat",
            vec![
                Resp::sse(with_usage(json!({"prompt_tokens":100,"completion_tokens":50,
                    "prompt_tokens_details":{"cached_tokens":20,"cache_write_tokens":10},
                    "completion_tokens_details":{"reasoning_tokens":30}}))),
                Resp::sse(with_usage(json!({"prompt_tokens":100,"completion_tokens":5,"cached_tokens":40}))),
                Resp::sse(with_usage(
                    json!({"prompt_tokens":5,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":20}}),
                )),
            ],
        );
        let anthropic = fixture("anthropic-text.sse").replace(
            r#""usage":{"output_tokens":3}"#,
            r#""usage":{"output_tokens":3,"cache_read_input_tokens":7,"cache_creation_input_tokens":9}"#,
        );
        server.route("/anthropic", vec![Resp::sse(anthropic)]);
        let openai = fixture("openai-responses.sse")
            .replace(r#""cached_tokens":20}"#, r#""cached_tokens":20,"cache_write_tokens":15}"#);
        server.route("/openai", vec![Resp::sse(openai)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let usage = |m: &Value, k: &str| m["usage"][k].as_i64();

        let m = ask(&h, "deepseek/deepseek-chat").await;
        assert_eq!(
            [
                usage(&m, "input"),
                usage(&m, "cache_read"),
                usage(&m, "cache_write"),
                usage(&m, "reasoning"),
                usage(&m, "output")
            ],
            [Some(70), Some(20), Some(10), Some(30), Some(50)],
            "{m}"
        );
        let m = ask(&h, "deepseek/deepseek-chat").await;
        assert_eq!([usage(&m, "input"), usage(&m, "cache_read")], [Some(60), Some(40)], "Kimi cached_tokens: {m}");
        let m = ask(&h, "deepseek/deepseek-chat").await;
        assert_eq!(usage(&m, "input"), Some(0), "clamped: {m}");

        let m = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(
            [usage(&m, "input"), usage(&m, "output"), usage(&m, "cache_read"), usage(&m, "cache_write")],
            [Some(10), Some(3), Some(7), Some(9)],
            "message_start input kept, delta cache fields applied: {m}"
        );

        let m = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!([usage(&m, "input"), usage(&m, "cache_write")], [Some(85), Some(15)], "{m}");
        h.shutdown().await;
    })
    .await
}

/// One `llm:stream` call at a given effort; the message as JSON.
async fn stream_effort(h: &Host, model: &str, effort: &str) -> Value {
    let f = h
        .lua()
        .load(
            r#"local ref, effort = ...
local m = assert(LLM:resolve(nil, ref))
return LLM:stream(nil, { model = m, effort = effort,
  messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)"#,
        )
        .into_function()
        .unwrap();
    let v: mlua::Value = f.call_async((model, effort)).await.unwrap();
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

/// SPEC §8.1: the idle watchdog and the response-header timeout share one base budget and scale
/// with the reasoning effort (high ×2, xhigh ×3; jcode provider/stream_timeout.rs).
#[tokio::test]
async fn idle_and_header_timeouts_scale_with_the_reasoning_effort() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        exec(&h, SPY_HTTP).await;
        for effort in ["low", "high", "xhigh"] {
            let msg = stream_effort(&h, "anthropic/claude-sonnet-5-5", effort).await;
            assert_eq!(msg["stop_reason"], "stop", "{effort}: {msg}");
        }
        let seen: Vec<(i64, i64)> = eval::<mlua::Table>(&h, "return SEEN")
            .await
            .sequence_values::<mlua::Table>()
            .map(|t| {
                let t = t.unwrap();
                (t.get("idle").unwrap(), t.get("header").unwrap())
            })
            .collect();
        let [(idle, header), high, xhigh] = seen[..] else { panic!("{seen:?}") };
        assert!(idle > 0 && idle == header, "one base budget for both: {seen:?}");
        assert_eq!(high, (idle * 2, header * 2), "high x2: {seen:?}");
        assert_eq!(xhigh, (idle * 3, header * 3), "xhigh x3: {seen:?}");
        h.shutdown().await;
    })
    .await
}

/// opencode Go's DeepSeek V4.1 Flash declares DeepSeek's own levels (low|high|max): the session
/// effort is clamped to them and sent as Responses `reasoning.effort`; max stays max (never
/// collapsed to high, a pi bug), xhigh is as near to high as to max and takes the lower (the
/// clamp's tie rule), off is "none".
#[tokio::test]
async fn opencode_go_deepseek_sends_high_and_max_as_they_are() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENCODE_API_KEY", "test-opencode");
        let server = MockServer::start().await;
        server.route("/og", (0..4).map(|_| Resp::sse(responses_text("ok"))).collect());
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-opencode-go": { "base_url": server.base, "routes": { "responses": { "path": "/og" } } } } }),
        )
        .await;
        exec(
            &h,
            r#"local m = assert(LLM:resolve(nil, "opencode-go/deepseek-v4.1-flash"))
               LLM:set_model(nil, m.ref, { save = false })
               for _, e in ipairs({ "high", "max", "xhigh", "off" }) do
                 LLM:set_effort(nil, e, { save = false })
                 LLM:stream(nil, { model = m, system = "S",
                   messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
               end"#,
        )
        .await;
        let sent: Vec<Value> = server.requests().iter().map(|r| r.json()["reasoning"]["effort"].clone()).collect();
        // high→high, max→max (never collapsed to high), xhigh→max through the model's explicit
        // effort_map (DeepSeek's own API reads xhigh as max), off→none
        assert_eq!(sent, [json!("high"), json!("max"), json!("max"), json!("none")]);
        h.shutdown().await;
    })
    .await
}

/// History with a tool call, then a second request built from what the first one returned.
const ROUND_TRIP: &str = r#"
local ref = ...
local m = assert(LLM:resolve(nil, ref))
local history = { { role = "user", content = { { type = "text", text = "read main" } } } }
local tools = { { name = "read", description = "Read a file", parameters = { type = "object", properties = { path = { type = "string" } } } } }
local first = LLM:stream(nil, { model = m, system = "S", messages = history, tools = tools, effort = "high" }, function() end)
history[#history + 1] = first
for _, b in ipairs(first.content) do
  if b.type == "tool_call" then
    history[#history + 1] = { role = "tool_result", tool_call_id = b.id, tool_name = b.name, content = { { type = "text", text = "fn main() {}" } } }
  end
end
LLM:stream(nil, { model = m, system = "S", messages = history, tools = tools, effort = "high" }, function() end)
"#;

/// DeepSeek interleaved thinking (models.dev `interleaved: reasoning_content`): an assistant turn
/// with tool calls carries its reasoning in the next request. On the chat wire (direct DeepSeek)
/// it is `reasoning_content` on that assistant message, verbatim.
#[tokio::test]
async fn compat_replays_reasoning_content_of_a_tool_call_turn() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                Resp::sse(fixture("openai-compat.sse")),
                Resp::sse(compat_events(&[compat_text("done"), compat_stop()])),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        h.lua().load(ROUND_TRIP).into_function().unwrap().call_async::<()>("deepseek/deepseek-reasoner").await.unwrap();
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        let msgs = reqs[1].json()["messages"].as_array().unwrap().clone();
        let asst = msgs.iter().find(|m| m["role"] == "assistant").expect("assistant message replayed");
        assert_eq!(asst["reasoning_content"], "Need to read the file.", "{asst}");
        assert_eq!(asst["tool_calls"][0]["id"], "call_abc", "{asst}");
        assert!(msgs.iter().any(|m| m["role"] == "tool" && m["tool_call_id"] == "call_abc"));
        h.shutdown().await;
    })
    .await
}

/// The same on opencode Go (Responses wire): the reasoning item the gateway returned is replayed
/// before the function call, so the gateway can hand DeepSeek its `reasoning_content` back
/// (before, only provider "openai" got its reasoning items replayed).
#[tokio::test]
async fn opencode_go_replays_the_reasoning_item_of_a_tool_call_turn() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENCODE_API_KEY", "test-opencode");
        let server = MockServer::start().await;
        server.route("/og", vec![Resp::sse(fixture("openai-responses.sse")), Resp::sse(responses_text("done"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-opencode-go": { "base_url": server.base, "routes": { "responses": { "path": "/og" } } } } }),
        )
        .await;
        h.lua().load(ROUND_TRIP).into_function().unwrap().call_async::<()>("opencode-go/deepseek-v4.1-flash").await.unwrap();
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        let input = reqs[1].json()["input"].as_array().unwrap().clone();
        let types: Vec<&str> = input.iter().map(|i| i["type"].as_str().unwrap_or("message")).collect();
        let r = types.iter().position(|t| *t == "reasoning").unwrap_or_else(|| panic!("no reasoning item: {types:?}"));
        let fc = types.iter().position(|t| *t == "function_call").expect("function call replayed");
        assert!(r < fc, "reasoning before its tool call: {types:?}");
        assert_eq!(input[r]["summary"][0]["text"], "Need to read the file.", "verbatim: {}", input[r]);
        assert_eq!(reqs[1].json()["reasoning"]["effort"], "high");
        h.shutdown().await;
    })
    .await
}
