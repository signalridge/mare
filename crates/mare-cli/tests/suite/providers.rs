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
        let v: mlua::Value = h
            .lua()
            .load(r#"
local m = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
local tok = mare.task.token()
mare.task.spawn(function() mare.task.sleep(200); tok:cancel() end)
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
