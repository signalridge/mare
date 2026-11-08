//! Providers against a scripted HTTP server (no tokens burned; after pi `*-sse-parsing` /
//! `*-compat` and Codex mock Responses tests): SSE replay per wire protocol, request body shape,
//! retry / no-retry by status, retry-after capping and a stream cut mid-message.

use std::sync::Arc;

use crate::common::*;
use mare_host::Host;
use serde_json::{Value, json};

/// Replays one request through `llm:stream` with a tool-call history (exercises tool results).
const STREAM: &str = r#"
local ref = ...
local m = assert(LLM:resolve(nil, ref), "unknown model " .. ref)
local history = {
  { role = "user", content = { { type = "text", text = "hi" } } },
  { role = "assistant", provider = "other", content = {
      { type = "text", text = "ok" },
      { type = "tool_call", id = "call_0", name = "read", arguments = { path = "a.txt" } } } },
  { role = "tool_result", tool_call_id = "call_0", tool_name = "read", content = { { type = "text", text = "FILE-A-CONTENT" } } },
  { role = "user", content = { { type = "text", text = "now read main" } } },
}
local events = {}
local msg = LLM:stream(nil, {
  model = m, system = "SYSTEM-PROMPT", messages = history, effort = "high",
  tools = { { name = "read", description = "Read a file", parameters = { type = "object", properties = { path = { type = "string" } }, required = { "path" } } } },
}, function(ev) events[#events + 1] = ev.type end)
msg.events = events
return msg
"#;

async fn provider_host(env: &mut TestEnv, server: &MockServer, extra: Value) -> Arc<Host> {
    for (k, v) in [
        ("OPENAI_API_KEY", "test-openai"),
        ("ANTHROPIC_API_KEY", "test-anthropic"),
        ("DEEPSEEK_API_KEY", "test-deepseek"),
        ("GEMINI_API_KEY", "test-google"),
    ] {
        env.set_var(k, v);
    }
    let base = &server.base;
    let h = env
        .host()
        .config(json!({ "plugins": {
            "provider-openai": { "base_url": format!("{base}/openai") },
            "provider-anthropic": { "base_url": format!("{base}/anthropic") },
            "provider-openai-compat": { "endpoints": { "deepseek": { "base_url": format!("{base}/compat") } } },
            "provider-google": { "base_url": format!("{base}/google") },
            "llm": { "retry_base_ms": 1 },
        } }))
        .config(extra)
        .no_session()
        .build()
        .await;
    global(&h, "LLM", h.service_table("llm").unwrap());
    h
}

async fn stream(h: &Host, model: &str) -> Value {
    let f = h.lua().load(STREAM).into_function().unwrap();
    let v: mlua::Value = f.call_async(model).await.unwrap_or_else(|e| panic!("{model}: {e}"));
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

/// The shared fixture shape: thinking + "Reading it now." + read(src/main.rs), usage 100/45/20.
fn assert_fixture_message(model: &str, msg: &Value, cache_write: i64) {
    assert!(msg.get("error").is_none_or(Value::is_null), "{model}: {msg}");
    let content = msg["content"].as_array().unwrap();
    let find = |t: &str| content.iter().find(|b| b["type"] == t).unwrap_or_else(|| panic!("{model}: no {t} in {msg}"));
    assert_eq!(find("text")["text"], "Reading it now.", "{model}");
    assert_eq!(find("thinking")["text"].as_str().unwrap().trim(), "Need to read the file.", "{model}");
    assert_eq!(find("tool_call")["arguments"]["path"], "src/main.rs", "{model}");
    assert_eq!(msg["stop_reason"], "tool_use", "{model}");
    let u = &msg["usage"];
    assert_eq!(
        (u["input"].as_i64(), u["output"].as_i64(), u["cache_read"].as_i64()),
        (Some(100), Some(45), Some(20)),
        "{model}: {u}"
    );
    assert_eq!(u["cache_write"], cache_write, "{model}");
    let events: Vec<&str> = msg["events"].as_array().unwrap().iter().filter_map(|e| e.as_str()).collect();
    for e in ["text_delta", "thinking_delta", "tool_call_start"] {
        assert!(events.contains(&e), "{model}: missing {e} in {events:?}");
    }
}

async fn replay(model: &str, prefix: &str, fixture_name: &str, cache_write: i64, path: &str, markers: &[&str]) {
    let mut env = TestEnv::new().await;
    let server = MockServer::start().await;
    server.route(prefix, vec![Resp::sse(fixture(fixture_name))]);
    let h = provider_host(&mut env, &server, json!({})).await;
    let msg = stream(&h, model).await;
    assert_fixture_message(model, &msg, cache_write);
    let req = server.requests().pop().expect("request recorded");
    assert!(req.path.starts_with(path), "{model}: path {}", req.path);
    for m in markers {
        assert!(req.body.contains(m), "{model}: request body lacks {m}: {}", req.body);
    }
    h.shutdown().await;
}

#[tokio::test]
async fn openai_responses_stream_and_request_shape() {
    local(replay(
        "openai/gpt-6.1-terra",
        "/openai",
        "openai-responses.sse",
        0,
        "/openai/responses",
        &["\"instructions\":\"SYSTEM-PROMPT\"", "function_call_output", "FILE-A-CONTENT"],
    ))
    .await
}

#[tokio::test]
async fn anthropic_stream_and_request_shape_with_cache_markers() {
    local(replay(
        "anthropic/claude-sonnet-5-5",
        "/anthropic",
        "anthropic.sse",
        5,
        "/anthropic/v1/messages",
        &["cache_control", "tool_result", "FILE-A-CONTENT"],
    ))
    .await
}

#[tokio::test]
async fn openai_compat_stream_and_request_shape() {
    local(replay(
        "deepseek/deepseek-reasoner",
        "/compat",
        "openai-compat.sse",
        0,
        "/compat/chat/completions",
        &["stream_options", "\"role\":\"tool\"", "FILE-A-CONTENT"],
    ))
    .await
}

#[tokio::test]
async fn google_stream_and_request_shape() {
    local(replay(
        "google/gemini-2.5-pro",
        "/google",
        "google.sse",
        0,
        "/google/models/gemini-2.5-pro:streamGenerateContent",
        &["functionResponse", "systemInstruction", "FILE-A-CONTENT"],
    ))
    .await
}

#[tokio::test]
async fn agent_request_carries_system_prompt_and_ordered_tool_schemas() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "model": "anthropic/claude-sonnet-5-5" })).await;
        let res = h.prompt("hello", json!({})).await.unwrap();
        assert_eq!(res["text"], "All done.", "{res}");
        let body = server.requests().pop().unwrap().json();
        assert!(body["system"].to_string().contains("mare"), "system prompt missing: {}", body["system"]);
        let bash = body["tools"].as_array().unwrap().iter().find(|t| t["name"] == "bash").expect("bash tool");
        let keys: Vec<&String> = bash["input_schema"]["properties"].as_object().unwrap().keys().collect();
        assert_eq!(keys.first().map(|k| k.as_str()), Some("description"), "param order: {keys:?}");
        assert!(!bash.to_string().contains("x-mare-order"), "the order hint must not reach the provider");
        h.shutdown().await;
    })
    .await
}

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
async fn server_error_retry_delay_is_capped() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        // retry-after: 100s, capped by retry_max_ms
        server.route(
            "/google",
            vec![Resp::status(503, "{}").header("retry-after", "100"), Resp::sse(fixture("google.sse"))],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retry_max_ms": 20 } } })).await;
        let t0 = std::time::Instant::now();
        let msg = stream(&h, "google/gemini-2.5-pro").await;
        assert_fixture_message("google", &msg, 0);
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "retry-after was not capped");
        assert_eq!(server.count("/google"), 2);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn auth_error_is_surfaced_without_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/compat", vec![Resp::status(401, r#"{"error":{"message":"bad key"}}"#)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let f = h.lua().load(STREAM).into_function().unwrap();
        let err = f.call_async::<mlua::Value>("deepseek/deepseek-reasoner").await;
        let text = match err {
            Err(e) => e.to_string(),
            Ok(v) => mare_shared::lua::lua_to_json(h.lua(), v).unwrap().to_string(),
        };
        assert!(text.contains("401") || text.contains("bad key"), "{text}");
        assert_eq!(server.count("/compat"), 1, "4xx must not be retried");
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

/// One Responses request with a session id (headers are per session), returning the result or
/// the error text.
async fn openai_call(h: &Host) -> Result<Value, String> {
    let code = r#"
local m = assert(LLM:resolve(nil, "openai/gpt-6.1-terra"))
local ok, res = pcall(function()
  return LLM:stream(nil, { model = m, system = "S", session_id = "sess-1",
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
end)
if ok and res.stop_reason ~= "error" then return res end
if ok then error(res.error) end
error(type(res) == "table" and (res.message or mare.json.encode(res)) or tostring(res))
"#;
    let f = h.lua().load(code).into_function().unwrap();
    match f.call_async::<mlua::Value>(()).await {
        Ok(v) => Ok(mare_shared::lua::lua_to_json(h.lua(), v).unwrap()),
        Err(e) => Err(e.to_string()),
    }
}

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

/// extension points (SPEC §1): configured headers, `provider/request` rewrites the wire request,
/// `provider/transport` can take it over (the WebSocket transport plugs in here), and
/// `provider/event` sees raw stream events
#[tokio::test]
async fn openai_request_transport_and_event_hooks() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/openai", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-openai": { "headers": { "x-org": "acme" } } } }),
        )
        .await;
        expose(&h);
        exec(
            &h,
            r#"
            EVENTS = 0
            C:on("provider/request", function(w) w.headers["x-hooked"] = "1"; return w end)
            C:on("provider/event", function(ev) EVENTS = EVENTS + 1 end)
            "#,
        )
        .await;
        openai_call(&h).await.unwrap();
        let req = &server.requests()[0];
        assert_eq!(req.header("x-org"), Some("acme"));
        assert_eq!(req.header("x-hooked"), Some("1"));
        assert!(eval::<i64>(&h, "return EVENTS").await > 0, "provider/event saw the stream");
        // a transport plugin answers instead of HTTP (replays the recorded stream, text marked)
        global(&h, "SSE", fixture("openai-responses.sse"));
        exec(
            &h,
            r#"
            C:on("provider/transport", function(t)
                VIA_TRANSPORT = t.request and t.request.headers["x-hooked"] == "1"
                local evs = {}
                for block in (SSE .. "\n\n"):gmatch("(.-)\n\n") do
                    local data = block:match("data: ([^\n]*)")
                    if data then evs[#evs + 1] = { data = data } end
                end
                local i = 0
                return { ok = true, status = 200, headers = {}, next_event = function() i = i + 1; return evs[i] end }
            end)
            "#,
        )
        .await;
        let res = openai_call(&h).await.unwrap();
        assert!(res.to_string().contains("Reading it now."), "{res}");
        assert!(eval::<bool>(&h, "return VIA_TRANSPORT == true").await, "transport got the rewritten request");
        assert_eq!(server.requests().len(), 1, "the transport took the request; no HTTP call");
        h.shutdown().await;
    })
    .await
}

/// One SSE event of the Responses API.
fn responses_event(data: Value) -> String {
    format!("event: {}\ndata: {data}\n\n", data["type"].as_str().unwrap())
}

/// A plain completed text answer (Responses API).
fn responses_text(text: &str) -> String {
    responses_event(json!({ "type": "response.output_item.done", "item": {
        "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": text }] } }))
        + &responses_event(json!({ "type": "response.completed", "response": { "usage": {} } }))
}

/// A response cut off at the output limit stays "length" even though it holds a tool call, and
/// the call never runs (SPEC §3.6): its arguments may be incomplete.
#[tokio::test]
async fn truncated_response_with_a_tool_call_never_runs_it() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let marker = env.cwd.join("written");
        let args = json!({ "path": marker, "content": "x" }).to_string();
        let truncated = responses_event(json!({ "type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "call_w", "name": "write", "arguments": args } }))
            + &responses_event(json!({ "type": "response.incomplete", "response": {
                "incomplete_details": { "reason": "max_output_tokens" }, "usage": {} } }));
        server.route("/openai", vec![Resp::sse(truncated), Resp::sse(responses_text("ok"))]);
        let h = provider_host(&mut env, &server, json!({ "model": "openai/gpt-6.1-terra" })).await;
        h.prompt("write it", json!({})).await.unwrap();
        assert!(!marker.exists(), "a tool call from a truncated response ran");
        let next = server.requests().pop().unwrap().json().to_string();
        assert!(next.contains("output token limit"), "the model must learn why: {next}");
        h.shutdown().await;
    })
    .await
}

/// Tool arguments that aren't valid JSON are never run as `{}`: the parse error goes back to the
/// model as the call's result (openai-compat, chat completions).
#[tokio::test]
async fn unparseable_tool_arguments_return_an_error_to_the_model() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let chunk = |delta: Value, finish: Value| {
            format!(
                "data: {}\n\n",
                json!({ "id": "c1", "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }] })
            )
        };
        let bad = chunk(
            json!({ "tool_calls": [{ "index": 0, "id": "call_b", "type": "function",
                    "function": { "name": "ls", "arguments": "{\"path\": " } }] }),
            Value::Null,
        ) + &chunk(json!({}), json!("tool_calls"))
            + "data: [DONE]\n\n";
        let done = chunk(json!({ "content": "ok" }), json!("stop")) + "data: [DONE]\n\n";
        server.route("/compat", vec![Resp::sse(bad), Resp::sse(done)]);
        let h = provider_host(&mut env, &server, json!({ "model": "deepseek/deepseek-reasoner" })).await;
        h.prompt("list", json!({})).await.unwrap();
        let next = server.requests().pop().unwrap().json().to_string();
        assert!(next.contains("arguments are not valid JSON"), "{next}");
        assert!(next.contains(r#"{\"path\": "#), "the raw arguments are replayed, not {{}}: {next}");
        h.shutdown().await;
    })
    .await
}
