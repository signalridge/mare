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
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(msg["error_kind"], "overloaded", "{msg}");
        assert_eq!(server.count("/anthropic"), 4, "1 + overloaded_retries (3)");
        h.shutdown().await;
    })
    .await
}

/// "Too many images" is its own kind in every provider (SPEC §5.5.1: the agent offloads images
/// and sends again) — not a rate limit ("too many"), not a context overflow, never retried as is.
#[tokio::test]
async fn too_many_images_is_an_image_limit_in_every_provider() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let anthropic = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.0.content: Too many images in request. Maximum is 100."}}"#;
        let openai = r#"{"error":{"message":"Too many images in request. Max is 500.","type":"invalid_request_error","code":null}}"#;
        let google = r#"{"error":{"code":400,"message":"The number of images in the request exceeds the limit.","status":"INVALID_ARGUMENT"}}"#;
        let compat = r#"{"error":{"message":"image exceeds the maximum allowed size"}}"#;
        server.route("/anthropic", vec![Resp::status(400, anthropic)]);
        server.route("/openai", vec![Resp::status(400, openai)]);
        server.route("/google", vec![Resp::status(400, google)]);
        server.route("/compat", vec![Resp::status(400, compat)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        for (model, route) in [
            ("anthropic/claude-sonnet-5-5", "/anthropic"),
            ("openai/gpt-6.1-terra", "/openai"),
            ("google/gemini-2.5-pro", "/google"),
            ("deepseek/deepseek-reasoner", "/compat"),
        ] {
            let msg = stream(&h, model).await;
            assert_eq!(msg["error_kind"], "image_limit", "{model}: {msg}");
            assert_eq!(server.count(route), 1, "{model}: not retried as is");
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_too_large_request_body_is_not_a_context_overflow() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/compat", vec![Resp::status(413, r#"{"error":{"message":"Request Entity Too Large"}}"#)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "deepseek/deepseek-reasoner").await;
        assert_eq!(msg["error_kind"], "payload_too_large", "{msg}");
        assert!(msg["error"].as_str().unwrap().contains("remove large images"), "{msg}");
        assert_eq!(server.count("/compat"), 1);
        h.shutdown().await;
    })
    .await
}

fn compat_events(events: &[Value]) -> String {
    events.iter().map(|e| format!("data: {e}\n\n")).collect::<String>() + "data: [DONE]\n\n"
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
async fn compat_tool_arguments_before_the_name_are_buffered_and_get_an_id() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let tc = |f: Value| json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":f}]}}]});
        let body = compat_events(&[
            tc(json!({"arguments":"{\"path\":"})),
            tc(json!({"name":"read","arguments":"\"a.txt\"}"})),
            tc(json!({"name":"read"})), // a repeated name is not concatenated
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]);
        server.route("/compat", vec![Resp::sse(body)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = stream(&h, "deepseek/deepseek-reasoner").await;
        let call = msg["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["type"] == "tool_call")
            .cloned()
            .unwrap_or_else(|| panic!("{msg}"));
        assert_eq!(call["name"], "read", "{call}");
        assert_eq!(call["arguments"]["path"], "a.txt", "{call}");
        assert!(call["id"].as_str().is_some_and(|id| id.starts_with("call_")), "{call}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn anthropic_malformed_streams_fail_without_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let no_id = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"name\":\"read\"}}\n\n";
        let garbage = "event: message_start\ndata: {not json\n\n";
        server.route("/anthropic", vec![Resp::sse(no_id), Resp::sse(garbage)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        for n in 1..=2 {
            let msg = stream(&h, "anthropic/claude-sonnet-5-5").await;
            assert_eq!(msg["error_kind"], "malformed_response", "{msg}");
            assert_eq!(server.count("/anthropic"), n, "not retried");
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn anthropic_pause_turn_and_refusal_map_to_their_own_stops() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let ev = |t: &str, d: Value| format!("event: {t}\ndata: {d}\n\n");
        let with_stop = |sr: &str| {
            [
                ev("message_start", json!({"type":"message_start","message":{"usage":{"input_tokens":1}}})),
                ev("content_block_start", json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srv_1","name":"web_search"}})),
                ev("content_block_delta", json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"x\"}"}})),
                ev("content_block_stop", json!({"type":"content_block_stop","index":0})),
                ev("message_delta", json!({"type":"message_delta","delta":{"stop_reason":sr}})),
                ev("message_stop", json!({"type":"message_stop"})),
            ]
            .concat()
        };
        server.route("/anthropic", vec![Resp::sse(with_stop("pause_turn")), Resp::sse(with_stop("refusal"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let paused = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(paused["stop_reason"], "paused", "{paused}");
        let raw = paused["content"].as_array().unwrap().iter().find(|b| b["type"] == "provider_raw").cloned().unwrap();
        assert_eq!(raw["raw"]["input"]["query"], "x", "server tool block kept raw for replay: {raw}");
        let refused = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(refused["stop_reason"], "filtered", "{refused}");
        assert_eq!(server.count("/anthropic"), 2, "neither is retried");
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

#[tokio::test]
async fn switching_models_converts_the_history_without_touching_it() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "models": { "anthropic/claude-sonnet-5-5": { "images": false } } })).await;
        let (unchanged, n): (bool, i64) = eval(
            &h,
            r#"
local m = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
local long_id = "fc_" .. string.rep("x", 70) .. "|rs_1"
local history = {
  { role = "user", content = { { type = "text", text = "look" }, { type = "image", data = "AAAA", mime = "image/png", path = "/tmp/shot.png" } } },
  { role = "assistant", provider = "openai", model = "gpt-6.1-terra", content = {
      { type = "thinking", text = "Earlier reasoning.", signature = "enc-openai" },
      { type = "tool_call", id = long_id, name = "read", arguments = { path = "a" } },
      { type = "tool_call", id = "call_2", name = "apply_patch", arguments = { input = "*** Begin Patch" } } } },
  { role = "tool_result", tool_call_id = long_id, tool_name = "read", content = { { type = "text", text = "A" } } },
  { role = "tool_result", tool_call_id = "call_2", tool_name = "apply_patch", content = { { type = "text", text = "applied" } } },
  { role = "user", content = { { type = "text", text = "go on" } } },
}
local before = mare.json.encode(history)
LLM:stream(nil, { model = m, messages = history,
  tools = { { name = "read", description = "r", parameters = { type = "object", properties = {} } } } }, function() end)
return mare.json.encode(history) == before, #history
"#,
        )
        .await;
        assert!(unchanged, "the caller's (session's) history must not be rewritten");
        assert_eq!(n, 5);
        let body = server.requests().pop().unwrap().json();
        let text = body.to_string();
        assert!(text.contains("Earlier reasoning."), "other model's thinking becomes text: {text}");
        assert!(!text.contains("enc-openai"), "never another provider's signature");
        assert!(text.contains("Attachment: /tmp/shot.png"), "images → paths when unsupported");
        assert!(text.contains("called tool apply_patch"), "a tool no longer offered becomes text");
        let ids: Vec<String> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .filter_map(|b| b["id"].as_str().or(b["tool_use_id"].as_str()).map(str::to_string))
            .collect();
        assert!(!ids.is_empty() && ids.iter().all(|id| id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')), "{ids:?}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_request_that_keeps_crashing_mare_is_not_sent_again() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        // three runs died while this request was in flight (each left its mark): the guard is in
        // core, so it holds whatever plugin sends the request
        let msg: mlua::Value = h
            .lua()
            .load(r#"
local m = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
local req = { model = m, session_id = "s1", messages = { { role = "user", content = { { type = "text", text = "boom" } } } } }
local fp = LLM:fingerprint(nil, req)
for _ = 1, 3 do mare.crash.begin(fp) end
return LLM:stream(nil, req, function() end)
"#)
            .eval_async()
            .await
            .unwrap();
        let msg = mare_shared::lua::lua_to_json(h.lua(), msg).unwrap();
        assert_eq!(msg["error_kind"], "crash_limit", "{msg}");
        assert!(msg["error"].as_str().unwrap().contains("crashed mare 3 times"), "{msg}");
        assert_eq!(server.count("/anthropic"), 0, "not sent");
        // asking again: still refused, and the refusal is not counted as another crash
        let again: mlua::Value = h
            .lua()
            .load(r#"
local m = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
return LLM:stream(nil, { model = m, session_id = "s1", messages = { { role = "user", content = { { type = "text", text = "boom" } } } } }, function() end)
"#)
            .eval_async()
            .await
            .unwrap();
        let again = mare_shared::lua::lua_to_json(h.lua(), again).unwrap();
        assert_eq!(again["error_kind"], "crash_limit", "{again}");
        assert!(again["error"].as_str().unwrap().contains("crashed mare 3 times"), "{again}");
        assert_eq!(server.count("/anthropic"), 0, "still not sent");
        // a crash guard that can't write its state degrades to unguarded, it doesn't fail requests
        let ok: mlua::Value = h
            .lua()
            .load(r#"
mare.crash.begin = function() error("read-only state dir") end
local m = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
return LLM:stream(nil, { model = m, messages = { { role = "user", content = { { type = "text", text = "other" } } } } }, function() end)
"#)
            .eval_async()
            .await
            .unwrap();
        let ok = mare_shared::lua::lua_to_json(h.lua(), ok).unwrap();
        assert!(ok.get("error").is_none_or(Value::is_null), "{ok}");
        assert_eq!(server.count("/anthropic"), 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn proxy_and_ca_misconfiguration_are_clear_errors() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("ALL_PROXY", "socks5://127.0.0.1:1080");
        let h = env.host().no_session().build().await;
        let err: String = eval(&h, r#"local ok, e = pcall(mare.http.request, { url = "http://127.0.0.1:9/", fresh = true }); return tostring(e)"#).await;
        assert!(err.contains("SOCKS proxies are not supported"), "{err}");
        h.shutdown().await;
        env.set_var("ALL_PROXY", "");
        env.set_var("MARE_CA_CERTIFICATE", env.cwd.join("missing.pem"));
        let h = env.host().no_session().build().await;
        let err: String = eval(&h, r#"local ok, e = pcall(mare.http.request, { url = "http://127.0.0.1:9/", fresh = true }); return tostring(e)"#).await;
        assert!(err.contains("MARE_CA_CERTIFICATE") && err.contains("PEM file"), "{err}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_key_helper_runs_once_per_interval_and_again_after_a_401() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let n = env.cwd.join("helper-runs");
        let cmd = format!("n=$(( $(cat '{0}' 2>/dev/null || echo 0) + 1 )); echo $n > '{0}'; echo key-$n", n.display());
        server.route("/compat", vec![Resp::sse(fixture("openai-compat.sse")), Resp::status(401, r#"{"error":{"message":"expired"}}"#), Resp::sse(fixture("openai-compat.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "providers": { "deepseek": { "api_key": { "cmd": ["sh", "-c", cmd], "refresh_interval_ms": 600000 } } } }),
        )
        .await;
        assert_fixture_message("compat", &stream(&h, "deepseek/deepseek-reasoner").await, 0);
        // the cached key is rejected: the helper runs again and the request is retried once
        assert_fixture_message("compat", &stream(&h, "deepseek/deepseek-reasoner").await, 0);
        let auth: Vec<String> = server.requests().iter().filter_map(|r| r.header("authorization").map(str::to_string)).collect();
        assert_eq!(auth, ["Bearer key-1", "Bearer key-1", "Bearer key-2"], "cached within the interval, refreshed on 401");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn concurrent_oauth_refreshes_spend_the_refresh_token_once() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let base = server.base.clone();
        server.route("/auth/oauth/token", vec![Resp::status(200, r#"{"access_token":"new-access","refresh_token":"r2","expires_in":3600}"#)]);
        server.route("/codex", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-openai": { "codex_base_url": format!("{base}/codex"), "auth_base_url": format!("{base}/auth") } } }),
        )
        .await;
        // an expired ChatGPT login; two requests (e.g. two sub-agents) need a refresh at once
        let both: mlua::Value = eval(
            &h,
            r#"
mare.fs.write(mare.paths.auth, mare.json.encode({ ["openai-codex"] = { type = "oauth", access = "old", refresh = "r1", expires = 0, account_id = "acct" } }), { mode = 384 })
local m = assert(LLM:resolve(nil, "openai/gpt-6.1-terra"))
local done = 0
local tx, rx = mare.task.channel()
for _ = 1, 2 do
  mare.task.spawn(function()
    local ok, msg = pcall(LLM.stream, LLM, nil, { model = m, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
    tx:send(ok and msg.stop_reason ~= "error" or tostring(ok and msg.error or msg))
  end)
end
local a, b = rx:recv(), rx:recv()
return (a == true and b == true) or (tostring(a) .. " | " .. tostring(b))
"#,
        )
        .await;
        assert!(matches!(both, mlua::Value::Boolean(true)), "both requests succeed: {both:?}");
        assert_eq!(server.count("/auth/oauth/token"), 1, "the second waiter re-reads the refreshed token instead of spending r1 again");
        let auths: Vec<String> = server.requests().iter().filter(|r| r.path.starts_with("/codex")).filter_map(|r| r.header("authorization").map(str::to_string)).collect();
        assert_eq!(auths, ["Bearer new-access", "Bearer new-access"]);
        h.shutdown().await;
    })
    .await
}

/// opencode Go (SPEC §5.1): every request of a session carries `x-opencode-session` with the
/// session id — the main request and auxiliary ones that don't pass a session id themselves.
#[tokio::test]
async fn opencode_go_sends_the_session_header_on_main_and_auxiliary_requests() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENCODE_API_KEY", "test-opencode");
        let server = MockServer::start().await;
        server.route(
            "/og",
            vec![Resp::sse(fixture("openai-responses.sse")), Resp::sse(fixture("openai-responses.sse"))],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-openai": { "opencode_go": { "base_url": format!("{}/og", server.base) } } } }),
        )
        .await;
        expose(&h);
        let sid: String = eval(
            &h,
            r#"local m = assert(LLM:resolve(nil, "opencode-go/crouton-alpha-free"))
               local msgs = { { role = "user", content = { { type = "text", text = "hi" } } } }
               local sid = S:info().id
               -- main request (the agent passes the session id) and an auxiliary one that doesn't
               LLM:stream(nil, { model = m, system = "S", session_id = sid, messages = msgs }, function() end)
               LLM:complete(nil, { model = m, system = "summarize", messages = msgs })
               return sid"#,
        )
        .await;
        assert!(!sid.is_empty());
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        for r in &reqs {
            assert!(r.path.ends_with("/og/responses"), "{}", r.path);
            assert_eq!(r.header("x-opencode-session"), Some(sid.as_str()), "same session value on every request");
            assert_eq!(r.header("authorization"), Some("Bearer test-opencode"));
            assert_eq!(r.header("session-id"), None, "Codex-only headers stay off other endpoints");
        }
        h.shutdown().await;
    })
    .await
}

/// opencode Go rejects `custom` (freeform) tools with a 400 (found by the Harbor evals): the
/// grammar tool apply_patch is declared as a function tool with an `input` parameter there.
#[tokio::test]
async fn opencode_go_declares_freeform_tools_as_function_tools() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENCODE_API_KEY", "test-opencode");
        let server = MockServer::start().await;
        server.route("/og", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-openai": { "opencode_go": { "base_url": format!("{}/og", server.base) } } } }),
        )
        .await;
        expose(&h);
        exec(
            &h,
            r#"local m = assert(LLM:resolve(nil, "opencode-go/crouton-alpha-free"))
               local def = assert(T:get(nil, "apply_patch"), "apply_patch is registered")
               local msgs = { { role = "user", content = { { type = "text", text = "hi" } } } }
               LLM:stream(nil, { model = m, system = "S", messages = msgs,
                 tools = { { name = "apply_patch", description = def.description, parameters = def.parameters } } }, function() end)"#,
        )
        .await;
        let reqs = server.requests();
        let body: serde_json::Value = serde_json::from_str(&reqs[0].body).unwrap();
        let tool = body["tools"].as_array().unwrap().iter().find(|t| t["name"] == "apply_patch").expect("apply_patch sent");
        assert_eq!(tool["type"], "function", "{tool}");
        assert!(tool["parameters"]["properties"]["input"].is_object(), "{tool}");
        h.shutdown().await;
    })
    .await
}

/// A local Responses WebSocket server: counts connections, records each `response.create`
/// frame and the handshake's `openai-beta` header, and answers every frame with the events of
/// the SSE fixture as text frames (the connection stays open, like the real endpoint).
async fn ws_server() -> (u16, Arc<std::sync::Mutex<(usize, Vec<Value>, Vec<String>)>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(std::sync::Mutex::new((0usize, vec![], vec![])));
    let events: Vec<String> =
        fixture("openai-responses.sse").lines().filter_map(|l| l.strip_prefix("data: ").map(str::to_string)).collect();
    let s2 = seen.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let seen = s2.clone();
            let events = events.clone();
            tokio::spawn(async move {
                let beta = Arc::new(std::sync::Mutex::new(String::new()));
                let b2 = beta.clone();
                #[allow(clippy::result_large_err)] // the signature tungstenite's callback requires
                let cb =
                    move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                          resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                        *b2.lock().unwrap() =
                            req.headers().get("openai-beta").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                        Ok(resp)
                    };
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(sock, cb).await else { return };
                {
                    let mut g = seen.lock().unwrap();
                    g.0 += 1;
                    g.2.push(beta.lock().unwrap().clone());
                }
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(t) = msg else { continue };
                    seen.lock().unwrap().1.push(serde_json::from_str(t.as_str()).unwrap());
                    for e in &events {
                        if ws.send(Message::Text(e.clone().into())).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (port, seen)
}

/// SPEC §4: Responses over one WebSocket (Codex responses_websocket.rs): `response.create`
/// frames with the Responses body, the beta header on the handshake, the connection reused by
/// the next turn instead of a new handshake.
#[tokio::test]
async fn openai_websocket_transport_reuses_one_connection_across_turns() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let (port, seen) = ws_server().await;
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-openai": {
                "base_url": format!("http://127.0.0.1:{port}/openai"), "transport": "websocket" } } }),
        )
        .await;
        let a = openai_call(&h).await.unwrap();
        let b = openai_call(&h).await.unwrap();
        assert_eq!(a["stop_reason"], b["stop_reason"]);
        assert!(!a["content"].as_array().unwrap().is_empty(), "{a}");
        let g = seen.lock().unwrap().clone();
        assert_eq!(g.0, 1, "one connection for both turns");
        assert_eq!(g.1.len(), 2);
        assert_eq!(g.1[0]["type"], "response.create");
        assert_eq!(g.1[0]["model"], "gpt-6.1-terra");
        assert!(g.1[0]["input"].is_array());
        assert_eq!(g.2[0], "responses_websockets=2026-02-06");
        assert!(server.requests().is_empty(), "nothing went over HTTP");
        h.shutdown().await;
    })
    .await
}

/// SPEC §4 / §8.1: a WebSocket that can't connect (no upgrade) falls back to HTTP streaming,
/// and the rest of the session stays on HTTP (no second handshake attempt).
#[tokio::test]
async fn openai_websocket_falls_back_to_http_when_the_upgrade_fails() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/openai",
            vec![
                Resp::status(404, "no websockets here"),
                Resp::sse(fixture("openai-responses.sse")),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        let h =
            provider_host(&mut env, &server, json!({ "plugins": { "provider-openai": { "transport": "websocket" } } }))
                .await;
        openai_call(&h).await.unwrap();
        openai_call(&h).await.unwrap();
        let reqs = server.requests();
        let upgrades = reqs.iter().filter(|r| r.header("upgrade").is_some()).count();
        assert_eq!(upgrades, 1, "one handshake attempt, then HTTP for the session");
        assert_eq!(reqs.len(), 3, "the failed handshake + two HTTP streams");
        h.shutdown().await;
    })
    .await
}

/// SPEC §4 extension points on every provider (not only OpenAI): the `headers` option, the
/// `provider/request` waterfall (here it injects a header) and `provider/event` (raw events).
#[tokio::test]
async fn anthropic_google_and_compat_share_the_request_and_event_hooks_and_headers() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic.sse"))]);
        server.route("/google", vec![Resp::sse(fixture("google.sse"))]);
        server.route("/compat", vec![Resp::sse(fixture("openai-compat.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": {
                "provider-anthropic": { "headers": { "x-team": "blue" } },
                "provider-google": { "headers": { "x-team": "blue" } },
                "provider-openai-compat": { "headers": { "x-team": "blue" } },
            } }),
        )
        .await;
        expose(&h);
        let counts: Vec<i64> = eval(
            &h,
            r#"local seen = {}
               C:on("provider/request", function(w) w.headers["x-hooked"] = w.provider; return w end)
               C:on("provider/event", function(ev, info) seen[info.provider] = (seen[info.provider] or 0) + 1 end)
               local msgs = { { role = "user", content = { { type = "text", text = "hi" } } } }
               for _, ref in ipairs({ "anthropic/claude-sonnet-5-5", "google/gemini-2.5-pro", "deepseek/deepseek-reasoner" }) do
                 local m = assert(LLM:resolve(nil, ref))
                 LLM:stream(nil, { model = m, system = "S", messages = msgs }, function() end)
               end
               return { seen.anthropic or 0, seen.google or 0, seen.deepseek or 0 }"#,
        )
        .await;
        assert!(counts.iter().all(|n| *n > 0), "provider/event fired for every provider: {counts:?}");
        let reqs = server.requests();
        assert_eq!(reqs.len(), 3);
        for (r, prov) in reqs.iter().zip(["anthropic", "google", "deepseek"]) {
            assert_eq!(r.header("x-team"), Some("blue"), "{}: headers option", r.path);
            assert_eq!(r.header("x-hooked"), Some(prov), "{}: provider/request rewrote it", r.path);
        }
        h.shutdown().await;
    })
    .await
}

/// Model catalogue (SPEC §4): a provider that lists models gets its cached list at registration
/// (no request on the startup path); after ui/ready a stale cache is refreshed in the background,
/// new models are added and the cache rewritten; the static table's entries are never replaced.
#[tokio::test]
async fn model_catalogue_reads_the_disk_cache_and_refreshes_in_the_background() {
    local(async {
        let mut env = TestEnv::new().await;
        let dir = env.home.path().join("state/models-cache");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("deepseek.json"), r#"{"fetched_at": 1, "models": [{"id": "cached-1"}]}"#).unwrap();
        let server = MockServer::start().await;
        server.route(
            "/compat/models",
            vec![Resp::status(
                200,
                r#"{"object":"list","data":[{"id":"deepseek-chat","context_length":1},{"id":"listed-2","context_length":65536}]}"#,
            )],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "catalog_refresh_ms": 0 } } })).await;
        global(&h, "C", mare_kernel::root_ctx(&h.kernel).unwrap());
        let cached: bool = eval(&h, "local m = LLM:resolve(nil, 'deepseek/cached-1'); return m.listed == true").await;
        assert!(cached, "the cached list is read at registration");
        assert_eq!(server.count("/compat/models"), 0, "no listing request on the startup path");
        exec(&h, "C:emit('ui/ready')").await;
        wait_until(10, "the refreshed model", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "local m = LLM:resolve(nil, 'deepseek/listed-2'); return m.listed == true").await }
        })
        .await;
        let (ctx_listed, ctx_static, name_static): (i64, i64, String) = eval(
            &h,
            r#"local l, s = LLM:resolve(nil, 'deepseek/listed-2'), LLM:resolve(nil, 'deepseek/deepseek-chat')
               return l.context_window, s.context_window, s.name"#,
        )
        .await;
        assert_eq!(ctx_listed, 65536);
        assert_eq!((ctx_static, name_static.as_str()), (128000, "DeepSeek V3.2"), "the static entry wins");
        let req = server.requests().into_iter().find(|r| r.path.starts_with("/compat/models")).unwrap();
        assert_eq!(req.header("authorization"), Some("Bearer test-deepseek"));
        let cache = std::fs::read_to_string(dir.join("deepseek.json")).unwrap();
        assert!(cache.contains("listed-2"), "the cache is rewritten: {cache}");
        h.shutdown().await;
    })
    .await
}

// ---- batch P: streaming edge cases, mid-stream errors, usage, crash guard ---------------------

/// One plain request (no history, no tools) returning the message.
async fn ask(h: &Host, model: &str) -> Value {
    let v: mlua::Value = h
        .lua()
        .load(
            r#"local ref = ...
local m = assert(LLM:resolve(nil, ref))
return LLM:stream(nil, { model = m, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)"#,
        )
        .into_function()
        .unwrap()
        .call_async::<mlua::Value>(model)
        .await
        .unwrap_or_else(|e| panic!("{model}: {e}"));
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

fn text_of(msg: &Value) -> String {
    msg["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "text")
        .map(|b| b["text"].as_str().unwrap())
        .collect()
}

fn compat_text(text: &str) -> Value {
    json!({"choices":[{"index":0,"delta":{"content":text}}]})
}

fn compat_stop() -> Value {
    json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
}

/// SSE frames cut between `\r` and `\n`, and a UTF-8 character split across chunks, reassemble
/// end to end (pi sse parsing tests; mare-binding sse.rs + the UTF-8 guard in mare.http).
#[tokio::test]
async fn sse_frames_split_mid_crlf_and_mid_character_reassemble() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let body: String = [compat_text("你好"), compat_text(" world"), compat_stop()]
            .iter()
            .map(|e| format!("data: {e}\r\n\r\n"))
            .collect::<String>()
            + "data: [DONE]\r\n\r\n";
        let mid_char = body.find("你").unwrap() + 1;
        let mid_crlf = body.find("\r\n\r\n").unwrap() + 1; // after the first `\r`
        let second_crlf = body[mid_crlf + 4..].find("\r\n").unwrap() + mid_crlf + 5;
        server.route("/compat", vec![Resp::sse(body).chunked(vec![mid_char, mid_crlf, second_crlf], 10)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let msg = ask(&h, "deepseek/deepseek-chat").await;
        assert_eq!(text_of(&msg), "你好 world", "{msg}");
        assert_eq!(server.count("/compat"), 1);
        h.shutdown().await;
    })
    .await
}

/// An SSE line over `sse_max_line_bytes`, or an event over `sse_max_event_bytes` (llm config), is
/// a malformed_response and not retried: bytes keep arriving, so the idle watchdog never fires.
#[tokio::test]
async fn sse_lines_and_events_over_the_configured_caps_fail_without_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let long_line = format!("data: {}\n\n", compat_text(&"x".repeat(4096)));
        let long_event: String =
            (0..8).map(|_| format!("data: {}\n", compat_text(&"y".repeat(400)))).collect::<String>() + "\n";
        let n = long_line.len();
        server.route(
            "/compat",
            vec![Resp::sse(long_line).chunked((1..n / 512).map(|i| i * 512).collect(), 1), Resp::sse(long_event)],
        );
        let caps = json!({ "plugins": { "llm": { "sse_max_line_bytes": 1024, "sse_max_event_bytes": 2048 } } });
        let h = provider_host(&mut env, &server, caps).await;
        for (n, what) in [(1, "line is longer than 1024"), (2, "event is larger than 2048")] {
            let msg = ask(&h, "deepseek/deepseek-chat").await;
            assert_eq!(msg["error_kind"], "malformed_response", "{msg}");
            assert!(msg.to_string().contains(what), "{msg}");
            assert_eq!(server.count("/compat"), n, "not retried");
        }
        h.shutdown().await;
    })
    .await
}

/// `: ping` comments keep a stream alive whose events are further apart than the idle limit
/// (the watchdog counts bytes, not events; Codex stream_idle_timeout).
#[tokio::test]
async fn heartbeat_comments_keep_the_idle_watchdog_alive() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let full = fixture("anthropic.sse");
        let split = full.find("event: content_block_start").unwrap();
        let ping = ": ping\n\n";
        let body = format!("{}{ping}{ping}{ping}{}", &full[..split], &full[split..]);
        let at: Vec<usize> = (0..=3).map(|i| split + i * ping.len()).collect();
        server.route("/anthropic", vec![Resp::sse(body).chunked(at, 250)]);
        let h =
            provider_host(&mut env, &server, json!({ "plugins": { "llm": { "stream_idle_timeout_ms": 500 } } })).await;
        let t0 = std::time::Instant::now();
        let msg = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_fixture_message("anthropic", &msg, 5);
        assert!(t0.elapsed() >= std::time::Duration::from_millis(900), "events were > idle apart");
        assert_eq!(server.count("/anthropic"), 1, "the heartbeats kept it alive: no retry");
        h.shutdown().await;
    })
    .await
}

/// Error events inside a 200 stream keep their code / type / status (Codex
/// sse/responses.rs:388-417): a 429 is a retried rate limit, an exhausted quota is final,
/// response.failed with server_is_overloaded counts against overloaded_retries.
#[tokio::test]
async fn mid_stream_error_events_are_classified_by_their_code() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let rate = compat_events(&[json!({"error":{"message":"slow down please","code":429}})]);
        let quota = compat_events(&[json!({"error":{"message":"no money","code":"insufficient_quota"}})]);
        server.route("/compat", vec![Resp::sse(rate), Resp::sse(fixture("openai-compat.sse")), Resp::sse(quota)]);
        let exhausted = "data: {\"error\":{\"code\":429,\"message\":\"Resource has been exhausted\",\"status\":\"RESOURCE_EXHAUSTED\"}}\n\n";
        server.route("/google", vec![Resp::sse(exhausted), Resp::sse(fixture("google.sse"))]);
        let overloaded = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        server.route("/anthropic", vec![Resp::sse(overloaded), Resp::sse(fixture("anthropic.sse"))]);
        let failed = responses_event(
            json!({"type":"response.failed","response":{"error":{"code":"server_is_overloaded","message":"busy"}}}),
        );
        server.route("/openai", vec![Resp::sse(failed)]);
        let h = provider_host(&mut env, &server, json!({})).await;

        assert_fixture_message("compat", &stream(&h, "deepseek/deepseek-reasoner").await, 0);
        assert_eq!(server.count("/compat"), 2, "a mid-stream 429 is retried");
        let msg = ask(&h, "deepseek/deepseek-chat").await;
        assert_eq!(msg["error_kind"], "quota", "{msg}");
        assert_eq!(server.count("/compat"), 3, "an exhausted quota is not retried");

        assert_fixture_message("google", &stream(&h, "google/gemini-2.5-pro").await, 0);
        assert_eq!(server.count("/google"), 2, "RESOURCE_EXHAUSTED mid-stream is a rate limit");

        assert_fixture_message("anthropic", &stream(&h, "anthropic/claude-sonnet-5-5").await, 5);
        assert_eq!(server.count("/anthropic"), 2);

        let msg = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(msg["error_kind"], "overloaded", "{msg}");
        assert_eq!(server.count("/openai"), 4, "1 + overloaded_retries (3)");
        h.shutdown().await;
    })
    .await
}

/// Chat Completions tool-call deltas: without an index they continue the call by id / the last
/// call (pi openai-completions.ts:488-509); calls interleaved by index stay apart.
#[tokio::test]
async fn compat_tool_calls_without_index_and_interleaved_by_index() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let tc = |c: Value| json!({"choices":[{"index":0,"delta":{"tool_calls":[c]}}]});
        let calls_stop = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
        let no_index = compat_events(&[
            tc(json!({"id":"c1","type":"function","function":{"name":"read","arguments":""}})),
            tc(json!({"function":{"arguments":"{\"path\":"}})),
            tc(json!({"id":"c1","function":{"arguments":"\"a.txt\"}"}})),
            calls_stop.clone(),
        ]);
        let interleaved = compat_events(&[
            tc(json!({"index":0,"id":"c1","function":{"name":"read","arguments":""}})),
            tc(json!({"index":1,"id":"c2","function":{"name":"grep","arguments":"{\"q\":"}})),
            tc(json!({"index":0,"function":{"arguments":"{\"path\":\"a.txt\"}"}})),
            tc(json!({"index":1,"function":{"arguments":"\"x\"}"}})),
            calls_stop,
        ]);
        server.route("/compat", vec![Resp::sse(no_index), Resp::sse(interleaved)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        let calls = |msg: &Value| -> Vec<Value> {
            msg["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_call").cloned().collect()
        };
        let msg = ask(&h, "deepseek/deepseek-chat").await;
        let c = calls(&msg);
        assert_eq!(c.len(), 1, "{msg}");
        assert_eq!((c[0]["id"].as_str(), c[0]["arguments"]["path"].as_str()), (Some("c1"), Some("a.txt")), "{msg}");
        let msg = ask(&h, "deepseek/deepseek-chat").await;
        let c = calls(&msg);
        assert_eq!(c.len(), 2, "{msg}");
        assert_eq!((c[0]["name"].as_str(), c[0]["arguments"]["path"].as_str()), (Some("read"), Some("a.txt")));
        assert_eq!((c[1]["name"].as_str(), c[1]["arguments"]["q"].as_str()), (Some("grep"), Some("x")));
        h.shutdown().await;
    })
    .await
}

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

/// Google: function calls without an id get distinct fallback ids; a blocked prompt is a
/// refusal (not retried); a 200 with a JSON body instead of SSE is read as the chunks.
#[tokio::test]
async fn google_missing_call_ids_blocked_prompts_and_json_bodies() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let two_calls = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read\",\"args\":{\"path\":\"a\"}}}]}}]}\n\n\
                         data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read\",\"args\":{\"path\":\"b\"}}}]},\"finishReason\":\"STOP\"}]}\n\n";
        let blocked = "data: {\"promptFeedback\":{\"blockReason\":\"SAFETY\"},\"usageMetadata\":{\"promptTokenCount\":3}}\n\n";
        let json_body = r#"[{"candidates":[{"content":{"parts":[{"text":"plain "}]}}]},{"candidates":[{"content":{"parts":[{"text":"json"}]},"finishReason":"STOP"}]}]"#;
        server.route("/google", vec![Resp::sse(two_calls), Resp::sse(blocked), Resp::status(200, json_body)]);
        let h = provider_host(&mut env, &server, json!({})).await;

        let msg = ask(&h, "google/gemini-2.5-pro").await;
        let ids: Vec<&str> = msg["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["type"] == "tool_call")
            .map(|b| b["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 2, "{msg}");
        assert!(ids[0] != ids[1] && ids.iter().all(|i| i.starts_with("read_")), "{ids:?}");

        let msg = ask(&h, "google/gemini-2.5-pro").await;
        assert_eq!(msg["error_kind"], "refusal", "{msg}");
        assert!(msg["error"].as_str().unwrap().contains("SAFETY"), "{msg}");
        assert_eq!(server.count("/google"), 2, "a blocked prompt is not retried");

        let msg = ask(&h, "google/gemini-2.5-pro").await;
        assert_eq!(text_of(&msg), "plain json", "{msg}");
        assert_eq!(server.count("/google"), 3);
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

/// Records what every provider passes to `mare.http.request` for its main request (timeouts,
/// `fresh`) — the wrapper calls through, so the request still reaches the mock server.
const SPY_HTTP: &str = r#"
SEEN = {}
local orig = mare.http.request
mare.http.request = function(o)
  if type(o) == "table" and o.method == "POST" then
    SEEN[#SEEN + 1] = { idle = o.idle_timeout_ms, header = o.header_timeout_ms, fresh = o.fresh == true, url = o.url }
  end
  return orig(o)
end
"#;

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

/// SPEC §8.1: the idle watchdog and the response-header timeout default to 300 s and scale with
/// the reasoning effort (high ×2, xhigh ×3; jcode provider/stream_timeout.rs).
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
        assert_eq!(seen, [(300_000, 300_000), (600_000, 600_000), (900_000, 900_000)]);
        h.shutdown().await;
    })
    .await
}

/// A transport failure (stream cut) retries on a new connection, never a pooled one; a rate
/// limit retry keeps the pool (jcode; SPEC §8.1).
#[tokio::test]
async fn a_transport_retry_uses_a_fresh_connection() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let full = fixture("anthropic.sse");
        let rate = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        server.route(
            "/anthropic",
            vec![
                Resp::sse(full.clone()).cut(full.len() / 2),
                Resp::sse(full.clone()),
                Resp::status(429, rate).header("retry-after", "0"),
                Resp::sse(full),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        exec(&h, SPY_HTTP).await;
        assert_fixture_message("anthropic", &stream(&h, "anthropic/claude-sonnet-5-5").await, 5);
        assert_fixture_message("anthropic", &stream(&h, "anthropic/claude-sonnet-5-5").await, 5);
        let fresh: Vec<bool> = eval::<mlua::Table>(&h, "return SEEN")
            .await
            .sequence_values::<mlua::Table>()
            .map(|t| t.unwrap().get("fresh").unwrap())
            .collect();
        assert_eq!(fresh, [false, true, false, false], "only the retry after the cut stream is fresh");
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

/// provider-openai pointed at the mock server's ChatGPT (`/codex`) and auth (`/auth`) routes.
async fn codex_host(env: &mut TestEnv, server: &MockServer) -> Arc<Host> {
    let base = server.base.clone();
    let h = provider_host(
        env,
        server,
        json!({ "plugins": { "provider-openai": { "codex_base_url": format!("{base}/codex"), "auth_base_url": format!("{base}/auth") } } }),
    )
    .await;
    expose(&h);
    h
}

/// Lua: write auth.json with one ChatGPT login.
const WRITE_LOGIN: &str = r#"
function LOGIN(access, refresh, expires, account)
  mare.fs.write(mare.paths.auth, mare.json.encode({ ["openai-codex"] = {
    type = "oauth", access = access, refresh = refresh, expires = expires, account_id = account } }), { mode = 384 })
end
function ASK()
  local m = assert(LLM:resolve(nil, "openai/gpt-6.1-terra"))
  local ok, msg = pcall(LLM.stream, LLM, nil, { model = m,
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
  if not ok then return type(msg) == "table" and (msg.message or mare.json.encode(msg)) or tostring(msg) end
  return msg.stop_reason == "error" and tostring(msg.error) or "ok"
end
"#;

fn codex_auths(server: &MockServer) -> Vec<String> {
    server
        .requests()
        .iter()
        .filter(|r| r.path.starts_with("/codex"))
        .filter_map(|r| r.header("authorization").map(str::to_string))
        .collect()
}

/// A refresh token the server says was already used, or revoked, is named as such (Codex
/// login/src/auth/manager.rs:1383-1401) — log in again; it is not retried.
#[tokio::test]
async fn a_used_or_revoked_refresh_token_says_so() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![
                Resp::status(400, r#"{"error":{"code":"refresh_token_reused","message":"x"}}"#),
                Resp::status(400, r#"{"error":"refresh_token_invalidated"}"#),
            ],
        );
        server.route("/codex", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        let used: String = eval(&h, r#"LOGIN("old", "r1", 0, "acct"); return ASK()"#).await;
        assert!(used.contains("refresh token was already used"), "{used}");
        let revoked: String = eval(&h, r#"LOGIN("old", "r1", 0, "acct"); return ASK()"#).await;
        assert!(revoked.contains("refresh token was revoked"), "{revoked}");
        assert_eq!(server.count("/auth/oauth/token"), 2, "one refresh attempt each, no retry");
        assert_eq!(server.count("/codex"), 0);
        h.shutdown().await;
    })
    .await
}

/// While a refresh waited for the auth lock, another process logged in to a different account:
/// the refresh is refused instead of spending the other account's token (Codex manager.rs:1715).
#[tokio::test]
async fn a_refresh_checks_the_account_after_waiting_for_the_lock() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(200, r#"{"access_token":"new","refresh_token":"r2","expires_in":3600}"#)],
        );
        server.route("/codex", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        let res: String = eval(
            &h,
            r#"
LOGIN("old", "r1", 0, "acct-a")
local lock_file = mare.lock.file
local guard = lock_file(mare.paths.auth .. ".lock", { timeout_ms = 5000 })
-- the refresh reads the account and then asks for the lock; wait for that ask (it can only be
-- granted after the release below), not for a fixed time that a loaded machine can overrun
local asked_tx, asked_rx = mare.task.channel()
mare.lock.file = function(...) asked_tx:send(true); return lock_file(...) end
local tx, rx = mare.task.channel()
mare.task.spawn(function() tx:send(ASK()) end)
asked_rx:recv()
mare.lock.file = lock_file
LOGIN("other", "rb", 0, "acct-b")
guard:release()
return rx:recv()"#,
        )
        .await;
        assert!(res.contains("signed in to another account"), "{res}");
        assert_eq!(server.count("/auth/oauth/token"), 0);
        h.shutdown().await;
    })
    .await
}

/// On a 401, auth.json is read again before refreshing (Codex manager.rs:1576-1590): a token
/// another process rotated meanwhile is used as is; only an unchanged one is refreshed.
#[tokio::test]
async fn a_401_rereads_auth_json_before_refreshing() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(200, r#"{"access_token":"refreshed","refresh_token":"r2","expires_in":3600}"#)],
        );
        let unauthorized = r#"{"error":{"message":"token expired"}}"#;
        server.route(
            "/codex",
            vec![
                Resp::status(401, unauthorized),
                Resp::sse(fixture("openai-responses.sse")),
                Resp::status(401, unauthorized),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        // another process rotates the token while the first request is in flight
        let res: String = eval(
            &h,
            r#"
LOGIN("old", "r1", mare.task.now() + 3600000, "acct")
local rotated = false
C:on("provider/request", function(w)
  if not rotated then rotated = true; LOGIN("rotated", "r9", mare.task.now() + 3600000, "acct") end
  return w
end)
return ASK()"#,
        )
        .await;
        assert_eq!(res, "ok");
        assert_eq!(codex_auths(&server), ["Bearer old", "Bearer rotated"]);
        assert_eq!(server.count("/auth/oauth/token"), 0, "the rotated token is used, not refreshed again");
        // unchanged on disk: the rejected token is refreshed, then the request retried once
        let res: String = eval(&h, r#"LOGIN("old", "r1", mare.task.now() + 3600000, "acct"); return ASK()"#).await;
        assert_eq!(res, "ok");
        assert_eq!(codex_auths(&server)[2..], ["Bearer old", "Bearer refreshed"]);
        assert_eq!(server.count("/auth/oauth/token"), 1);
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
            json!({ "plugins": { "provider-openai": { "opencode_go": { "base_url": format!("{}/og", server.base) } } } }),
        )
        .await;
        exec(
            &h,
            r#"local m = assert(LLM:resolve(nil, "opencode-go/deepseek-v4.1-flash"))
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
            json!({ "plugins": { "provider-openai": { "opencode_go": { "base_url": format!("{}/og", server.base) } } } }),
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
