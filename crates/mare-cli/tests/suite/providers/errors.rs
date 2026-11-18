//! Error classification: limits, oversize bodies, malformed streams and mid-stream error events.

use super::*;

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
local m = assert(LLM:resolve("anthropic/claude-sonnet-5-5"))
local req = { model = m, session_id = "s1", messages = { { role = "user", content = { { type = "text", text = "boom" } } } } }
local fp = LLM:fingerprint(req)
for _ = 1, 3 do mare.crash.begin(fp) end
return LLM:stream(req, function() end)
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
local m = assert(LLM:resolve("anthropic/claude-sonnet-5-5"))
return LLM:stream({ model = m, session_id = "s1", messages = { { role = "user", content = { { type = "text", text = "boom" } } } } }, function() end)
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
local m = assert(LLM:resolve("anthropic/claude-sonnet-5-5"))
return LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "other" } } } } }, function() end)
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
        let json_body = r#"[{"candidates":[{"content":{"parts":[{"text":"plain "}]}}]},{"candidates":[{"content":{"parts":[{"text":"json"},{"functionCall":{"name":"read","args":{"n":null,"a":[],"o":{}}}}]},"finishReason":"STOP"}]}]"#;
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
        let call = msg["content"].as_array().unwrap().iter().find(|b| b["type"] == "tool_call").unwrap();
        assert_eq!(call["arguments"], json!({"n":null,"a":[],"o":{}}));
        assert_eq!(server.count("/google"), 3);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn google_rejects_missing_and_non_object_tool_arguments_in_sse_and_json() {
    local(async {
        for as_sse in [true, false] {
            for (label, arguments) in [
                ("false", Some(json!(false))), ("null", Some(json!(null))),
                ("array", Some(json!([]))), ("string", Some(json!("{}"))),
            ] {
                let mut env = TestEnv::new().await;
                let server = MockServer::start().await;
                let mut function = json!({"name":"root_args_probe"});
                if let Some(value) = arguments { function["args"] = value; }
                let chunk = json!({"candidates":[{"content":{"parts":[{"functionCall":function}]},"finishReason":"STOP"}]});
                let first = if as_sse { Resp::sse(format!("data: {chunk}\n\n")) } else { Resp::status(200, chunk.to_string()) };
                let done = json!({"candidates":[{"content":{"parts":[{"text":"done"}]},"finishReason":"STOP"}]});
                server.route("/google", vec![first, Resp::sse(format!("data: {done}\n\n"))]);
                let h = provider_host(&mut env, &server, json!({ "model":"google/gemini-2.5-pro" })).await;
                expose(&h);
                exec(&h, r#"RAN, VOTES = 0, 0
                    T:register("root_args_probe", { description = "probe", parameters = { type = "object" }, execute = function() RAN = RAN + 1 return "ran" end })
                    C.cordis:get("policy"):voter("tool/before", function(call) if call.name == "root_args_probe" then VOTES = VOTES + 1 end end)"#).await;
                let result = h.prompt("go", json!({})).await.unwrap();
                let (ran, votes): (i64, i64) = eval(&h, "return RAN, VOTES").await;
                assert_eq!((ran, votes), (0, 0), "{label}, sse={as_sse}: {result}");
                assert!(result.to_string().contains("arguments"), "{label}, sse={as_sse}: {result}");
                h.shutdown().await;
            }
        }
    }).await
}

#[tokio::test]
async fn streamed_function_calls_handle_empty_and_missing_json_arguments() {
    local(async {
        for (model, route, kind, explicit_empty) in [
            ("openai/gpt-6.1-terra", "/openai", "missing", false),
            ("openai/gpt-6.1-terra", "/openai", "empty", false),
            ("openai/gpt-6.1-terra", "/openai", "object", true),
            ("deepseek/deepseek-chat", "/compat", "missing", false),
            ("deepseek/deepseek-chat", "/compat", "empty", true),
            ("deepseek/deepseek-chat", "/compat", "object", true),
            ("deepseek/deepseek-chat", "/compat", "bad", false),
            ("deepseek/deepseek-chat", "/compat", "array", false),
            ("deepseek/deepseek-chat", "/compat", "null", false),
            ("deepseek/deepseek-chat", "/compat", "boolean", false),
            ("deepseek/deepseek-chat", "/compat", "required", false),
            ("anthropic/claude-sonnet-5-5", "/anthropic", "missing", false),
            ("anthropic/claude-sonnet-5-5", "/anthropic", "empty", true),
            ("anthropic/claude-sonnet-5-5", "/anthropic", "explicit", true),
            ("anthropic/claude-sonnet-5-5", "/anthropic", "bad", false),
            ("anthropic/claude-sonnet-5-5", "/anthropic", "array", false),
            ("anthropic/claude-sonnet-5-5", "/anthropic", "required", false),
            ("anthropic/claude-sonnet-5-5", "/anthropic", "nonempty", true),
            ("anthropic/claude-sonnet-5-5", "/anthropic", "initial", true),
        ] {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let events = if route == "/openai" {
                let mut item = json!({"type":"function_call","id":"i","call_id":"call-1","name":"root_args_probe"});
                if kind == "empty" { item["arguments"] = json!(""); }
                if kind == "object" { item["arguments"] = json!("{}"); }
                vec![json!({"type":"response.output_item.done", "item":item}), json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1,"output_tokens":1}}})]
            } else if route == "/compat" {
                let mut function = json!({"name":"root_args_probe"});
                if kind == "empty" { function["arguments"] = json!(""); }
                if kind == "object" { function["arguments"] = json!("{}"); }
                if kind == "required" { function["arguments"] = json!(""); }
                if kind == "bad" { function["arguments"] = json!("{"); }
                if kind == "array" { function["arguments"] = json!("[]"); }
                if kind == "null" { function["arguments"] = json!(null); }
                if kind == "boolean" { function["arguments"] = json!(false); }
                vec![json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call-1","type":"function","function":function}]}}]}), json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})]
            } else {
                let mut block = json!({"type":"tool_use","id":"call-1","name":"root_args_probe"});
                if explicit_empty || ["empty", "required", "bad", "array"].contains(&kind) { block["input"] = json!({}); }
                if kind == "initial" { block["input"] = json!({"x":7}); }
                let mut events = vec![
                    json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":block}),
                ];
                if ["empty", "required", "bad", "array", "nonempty", "initial"].contains(&kind) {
                    let fragment = match kind { "bad" => "{", "array" => "[]", "nonempty" => "{\"x\":1}", _ => "" };
                    events.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":fragment}}));
                }
                events.extend([json!({"type":"content_block_stop","index":0}), json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}), json!({"type":"message_stop"})]);
                events
            };
            let sse = events.iter().map(|event| {
                if route == "/anthropic" { format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()) }
                else { format!("data: {event}\n\n") }
            }).collect::<String>();
            let done = if route == "/openai" {
                vec![json!({"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}}), json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1,"output_tokens":1}}})]
            } else if route == "/compat" {
                vec![json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]})]
            } else {
                vec![json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"done"}}), json!({"type":"content_block_stop","index":0}), json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}), json!({"type":"message_stop"})]
            }.iter().map(|event| format!("data: {event}\n\n")).collect::<String>();
            server.route(route, vec![Resp::sse(sse), Resp::sse(done)]);
            let h = provider_host(&mut env, &server, json!({"model":model})).await;
            expose(&h);
            exec(&h, &format!(r#"RAN, VOTES = 0, 0
                T:register("root_args_probe", {{ description = "probe", parameters = {{ type = "object", required = {} }}, execute = function(args) RAN = RAN + 1 ARG_X = args.x ARG_JSON = mare.json.encode_strict(args) return "ran" end }})
                C.cordis:get("policy"):voter("tool/before", function(call) if call.name == "root_args_probe" then VOTES = VOTES + 1 end end)"#, if kind == "required" { "{\"x\"}" } else { "mare.json.array()" })).await;
            let result = h.prompt("go", json!({})).await.unwrap();
            let (ran, votes): (i64, i64) = eval(&h, "return RAN, VOTES").await;
            let expected = i64::from(explicit_empty);
            assert_eq!((ran, votes), (expected, expected), "{model}, {kind}: {result}");
            if route == "/compat" && kind == "empty" {
                let received: String = eval(&h, "return ARG_JSON").await;
                assert_eq!(serde_json::from_str::<Value>(&received).unwrap(), json!({}), "{model}: {received}");
                assert_eq!(received, "{}", "compat empty arguments must reach the tool as an empty JSON object");
            }
            if kind == "nonempty" { assert_eq!(eval::<i64>(&h, "return ARG_X").await, 1); }
            if kind == "initial" { assert_eq!(eval::<i64>(&h, "return ARG_X").await, 7); }
            if !explicit_empty && kind != "required" { assert!(result.to_string().contains("arguments"), "{model}, {kind}: {result}"); }
            h.shutdown().await;
        }
    }).await
}

#[tokio::test]
async fn google_text_events_skip_tool_argument_decoding() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let events = [
            json!({"candidates":[{"content":{"parts":[{"text":"one"}]}}]}),
            json!({"candidates":[{"content":{"parts":[{"text":"two"}]}}]}),
            json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"n":null,"a":[],"o":{}}}}]},"finishReason":"STOP"}]}),
        ];
        let sse = events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>();
        server.route("/google", vec![Resp::sse(sse)]);
        let h = provider_host(&mut env, &server, json!({})).await;
        exec(&h, r#"LOSSLESS_DECODES = 0 local original = mare.json.decode_lossless
            mare.json.decode_lossless = function(...) LOSSLESS_DECODES = LOSSLESS_DECODES + 1 return original(...) end"#).await;
        let result = ask(&h, "google/gemini-2.5-pro").await;
        assert_eq!(text_of(&result), "onetwo");
        let call = result["content"].as_array().unwrap().iter().find(|v| v["type"] == "tool_call").unwrap();
        assert_eq!(call["arguments"], json!({"n":null,"a":[],"o":{}}));
        assert_eq!(eval::<i64>(&h, "return LOSSLESS_DECODES").await, 1, "only the tool-bearing event needs the second decode");
        h.shutdown().await;
    }).await
}

/// PROV-E1 / others #2: Context overflow patterns across ~15+ providers and non-overflow
/// exclusions (pi `overflow.test.ts:35-161`, opencode `provider-error.test.ts:7-60`,
/// dsh `service.spec.ts:120-134`).
#[tokio::test]
async fn context_overflow_patterns_cover_providers_and_exclude_rate_limits() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let overflow_msgs = [
            "Prompt too long",                                                                     // z.ai 1261
            "Prompt exceeds max length",                                                           // z.ai CN 1261
            "Prompt 超长",                                                                         // z.ai CN
            "This model's maximum prompt length is 131072 but the request contains 537812",        // xAI
            "Please reduce the length of the messages or completion",                              // Groq
            "The input (516368 tokens) is longer than the model's context length (262144).",       // Together
            "the request exceeds the available context size, try increasing it",                   // llama.cpp
            "tokens to keep from the initial prompt is greater than the context length",           // LM Studio
            "Your request exceeded model token limit: 128000 (requested: 140000)",                 // Kimi For Coding
            "Prompt contains 50000 tokens, too large for model with 32768 maximum context length", // Mistral
            "Range of input length should be [1, 129024]",                                         // DashScope
            "prompt too long; exceeded max context length by 100918 tokens",                       // Ollama
            "Prompt has 256,468 tokens, but the configured context size is 256,000 tokens",        // DS4
            "Requested input length 600010 exceeds maximum input length 131071",                   // DeepInfra
            "`inputs` tokens + `max_new_tokens` must be <= 131073",                                // HF TGI
            "number of input tokens exceeds maximum length",                                       // Amazon Nova
            "This text request is too large for the model's configured input limit.",              // OpenCode Go
            "exceeded this model context window limit",                                            // Cloudflare
            "输入长度超过模型最大上下文限制",                                                      // Chinese
        ];
        let mut compat_resps: Vec<Resp> =
            overflow_msgs.iter().map(|m| Resp::status(400, json!({"error": {"message": m}}).to_string())).collect();
        compat_resps.push(Resp::status(400, ""));
        server.route("/compat", compat_resps);
        server.route("/cerebras", vec![Resp::status(400, "")]);

        // Exclusions: rate limits and Cohere max_tokens validation must NOT be context_overflow.
        let exclusion_msgs = [
            (429, "Throttling error: Too many tokens, please wait before trying again."),
            (400, "max_tokens must be less than or equal to 4096"),
            (429, "Rate limit exceeded, please retry after 30 seconds."),
            (429, "Token usage per minute exceeds the limit of 10000"),
            (429, "Rate limit exceeded: prompt is too long"),
        ];
        let mut anthropic_resps: Vec<Resp> = Vec::new();
        for (status, m) in &exclusion_msgs {
            anthropic_resps.push(
                Resp::status(*status, json!({"type": "error", "error": {"type": "error", "message": m}}).to_string())
                    .header("retry-after", "0"),
            );
            if *status == 429 {
                anthropic_resps.push(Resp::sse(fixture("anthropic.sse")));
            }
        }
        server.route("/anthropic", anthropic_resps);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 },
                    "cerebras": {
                        "api": "openai-compat",
                        "base_url": format!("{}/cerebras", server.base),
                        "api_key": "test-key",
                        "models": { "llama-3.3-70b": {} }
                    }
                }
            }),
        )
        .await;

        for (idx, expected_msg) in overflow_msgs.iter().enumerate() {
            let msg = stream(&h, "deepseek/deepseek-chat").await;
            assert_eq!(msg["error_kind"], "context_overflow", "case {idx} ({expected_msg}): {msg}");
        }
        assert_eq!(server.count("/compat"), overflow_msgs.len(), "overflows must not be retried");

        // 1) Bedrock throttling "Too many tokens" -> retried as rate_limit, succeeds on 2nd try
        let m1 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(m1["stop_reason"], "error", "Bedrock throttling should retry and succeed: {m1}");
        // 2) Cohere max_tokens -> invalid, NOT context_overflow
        let m2 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(m2["error_kind"], "invalid", "Cohere max_tokens must not be context_overflow: {m2}");
        // 3) Generic rate limit -> retried as rate_limit, succeeds
        let m3 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(m3["stop_reason"], "error", "rate limit should retry and succeed: {m3}");
        // 4) Minute rate limit with "exceeds the limit of N" -> retried as rate_limit, succeeds
        let m4 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(m4["stop_reason"], "error", "minute rate limit must retry and succeed: {m4}");
        // 5) Rate limit whose message also contains provider overflow wording -> exclusion still wins
        let m5 = stream(&h, "anthropic/claude-sonnet-5-5").await;
        assert_ne!(m5["stop_reason"], "error", "rate-limit exclusion must override provider overflow: {m5}");

        // Cerebras bodyless 400 through the real compat provider route -> context_overflow (pi overflow.test.ts:133-139)
        let cerebras_msg = stream(&h, "cerebras/llama-3.3-70b").await;
        assert_eq!(
            cerebras_msg["error_kind"], "context_overflow",
            "Cerebras bodyless 400 must be context_overflow: {cerebras_msg}"
        );
        let deepseek_msg = stream(&h, "deepseek/deepseek-chat").await;
        assert_eq!(
            deepseek_msg["error_kind"], "invalid",
            "Non-Cerebras bodyless 400 must not be context_overflow: {deepseek_msg}"
        );

        h.shutdown().await;
    })
    .await
}

/// PROV-E1 / others #2: Silent overflow (z.ai stop with input+cache_read > context_window;
/// Xiaomi MiMo length stop with output==0 and input >= 99% context_window) triggers compaction
/// (pi `overflow.ts:159-175`, `overflow.test.ts:192-234`).
#[tokio::test]
async fn silent_overflow_is_detected_by_agent_loop_and_triggers_compaction() {
    local(async {
        for (case_name, finish_reason, input_tokens, output_tokens) in [
            ("zai_silent_stop", "stop", 130_000, 10),
            ("mimo_filled_length", "length", 127_500, 0),
        ] {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let first = compat_events(&[
                json!({"choices":[{"index":0,"delta":{"content": if finish_reason == "stop" { "partial" } else { "" }},"finish_reason":finish_reason}],"usage":{"prompt_tokens":input_tokens,"completion_tokens":output_tokens,"total_tokens":input_tokens + output_tokens}}),
            ]);
            let second = compat_events(&[
                json!({"choices":[{"index":0,"delta":{"content":"recovered"},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":5,"total_tokens":105}}),
            ]);
            server.route("/compat", vec![Resp::sse(first), Resp::sse(second)]);
            let h = provider_host(&mut env, &server, json!({
                "model": "deepseek/deepseek-chat",
                "providers": { "deepseek": { "models": { "deepseek-chat": { "context_window": 128000 } } } }
            })).await;
            expose(&h);
            exec(&h, r#"COMPACTED = 0
                K = C.cordis:get("compact")
                K.run = function(_, opts) COMPACTED = COMPACTED + 1 return true end"#).await;
            let result = h.prompt("go", json!({})).await.unwrap();
            let compacted: i64 = eval(&h, "return COMPACTED").await;
            assert_eq!(compacted, 1, "{case_name}: silent overflow must trigger compaction: {result}");
            assert_eq!(server.count("/compat"), 2, "{case_name}: should retry after compaction");
            h.shutdown().await;
        }
    })
    .await
}

/// PROV-E1 / magpie #2: When 400 says the prompt fits in context_window and only prompt + max_tokens
/// exceeds the window, retry once with max_tokens = remaining window instead of compacting
/// (magpie `reply_room_test.go:66-136`).
#[tokio::test]
async fn max_tokens_exceeding_remaining_window_retries_with_remaining_room() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let too_high_cap = json!({
            "error": {
                "message": "This model's maximum context length is 1000000 tokens. However, you requested 1100000 tokens (706784 in the messages, 393216 in the completion). Please reduce the length of the messages or completion.",
                "type": "invalid_request_error",
                "code": "invalid_request_error"
            }
        });
        let small_valid_room = json!({
            "error": {
                "message": "This model's maximum context length is 1000000 tokens. However, you requested 1380000 tokens (996000 in the messages, 384000 in the completion).",
                "type": "invalid_request_error"
            }
        });
        let too_little_room = json!({
            "error": {
                "message": "This model's maximum context length is 1000000 tokens. However, you requested 1380000 tokens (999500 in the messages, 380500 in the completion).",
                "type": "invalid_request_error"
            }
        });
        server.route(
            "/compat",
            vec![
                Resp::status(400, too_high_cap.to_string()),
                Resp::sse(fixture("openai-compat.sse")),
                Resp::status(400, small_valid_room.to_string()),
                Resp::sse(fixture("openai-compat.sse")),
                Resp::status(400, too_little_room.to_string()),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;

        let msg = stream(&h, "deepseek/deepseek-reasoner").await;
        assert_ne!(msg["stop_reason"], "error", "should retry with remaining window and succeed: {msg}");
        assert_eq!(server.count("/compat"), 2, "must retry once with capped max_tokens");
        let reqs = server.requests();
        let second_body: Value = serde_json::from_str(&reqs[1].body).unwrap();
        assert_eq!(second_body["max_tokens"], 293216, "second request must cap max_tokens to 1000000 - 706784");

        // Room < 8192 but valid (4000 left) must ALSO retry with capped max_tokens = 4000
        let msg_4k = stream(&h, "deepseek/deepseek-reasoner").await;
        assert_ne!(msg_4k["stop_reason"], "error", "4000 remaining room must retry and succeed: {msg_4k}");
        assert_eq!(server.count("/compat"), 4, "4000 remaining room must retry once");
        let reqs = server.requests();
        let fourth_body: Value = serde_json::from_str(&reqs[3].body).unwrap();
        assert_eq!(fourth_body["max_tokens"], 4000, "fourth request must cap max_tokens to 4000");

        // Genuinely tiny room (500 left) must NOT retry and must surface as context_overflow
        let overflow = stream(&h, "deepseek/deepseek-reasoner").await;
        assert_eq!(overflow["error_kind"], "context_overflow", "{overflow}");
        assert_eq!(server.count("/compat"), 5, "tiny room (500) must not retry");
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 / magpie #8: Chinese quota/rate-limit wording and per-minute 429 vs quota
/// (magpie `routing.go:616-679`, `fallback.go:1665-1675`).
#[tokio::test]
async fn chinese_error_wording_and_per_minute_429_classification() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                // 1) DashScope 429 TPM rate limit with "Allocated quota exceeded" -> rate_limit (retryable)
                Resp::status(
                    429,
                    r#"{"error":{"message":"Allocated quota exceeded, please increase your quota limit."}}"#,
                )
                .header("retry-after", "0"),
                Resp::sse(fixture("openai-compat.sse")),
                // 2) Chinese rate limit -> rate_limit (retryable)
                Resp::status(429, r#"{"error":{"message":"请求过于频繁，超出TPM限制，请稍后重试"}}"#)
                    .header("retry-after", "0"),
                Resp::sse(fixture("openai-compat.sse")),
                // 3) Chinese balance exhausted -> quota (non-retryable)
                Resp::status(429, r#"{"error":{"message":"账户余额不足，请充值后重试"}}"#),
                // 4) 429 with longer window ("per minute" + "in 2 hours") -> quota (non-retryable)
                Resp::status(429, r#"{"error":{"message":"rate limit per minute exceeded, quota resets in 2 hours"}}"#),
                // 5) 429 with OpenAI quota-exhaustion wording (plan and billing details) -> quota (non-retryable, dsh service.spec.ts:142)
                Resp::status(429, r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details."}}"#),
                // 6) 429 with type="insufficient_quota" and NO code (compat gateway) -> quota (non-retryable)
                Resp::status(429, r#"{"error":{"message":"Quota exceeded for this organization","type":"insufficient_quota"}}"#),
                // 7) 429 minute rate limit that also mentions "check billing" -> rate_limit (retryable)
                Resp::status(429, r#"{"error":{"message":"Rate limit per minute exceeded, please check billing settings and retry"}}"#)
                    .header("retry-after", "0"),
                Resp::sse(fixture("openai-compat.sse")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
            }),
        )
        .await;

        let m1 = stream(&h, "deepseek/deepseek-chat").await;
        assert_ne!(m1["stop_reason"], "error", "DashScope 429 Allocated quota exceeded must retry: {m1}");

        let m2 = stream(&h, "deepseek/deepseek-chat").await;
        assert_ne!(m2["stop_reason"], "error", "Chinese TPM rate limit must retry: {m2}");

        let m3 = stream(&h, "deepseek/deepseek-chat").await;
        assert_eq!(m3["error_kind"], "quota", "Chinese 余额不足 must be non-retryable quota: {m3}");

        let m4 = stream(&h, "deepseek/deepseek-chat").await;
        assert_eq!(m4["error_kind"], "quota", "429 with longer window (hours) must be quota: {m4}");

        let m5 = stream(&h, "deepseek/deepseek-chat").await;
        assert_eq!(m5["error_kind"], "quota", "429 exceeded your current quota must be quota: {m5}");

        let m6 = stream(&h, "deepseek/deepseek-chat").await;
        assert_eq!(m6["error_kind"], "quota", "429 with type=insufficient_quota and no code must be quota: {m6}");

        let m7 = stream(&h, "deepseek/deepseek-chat").await;
        assert_ne!(m7["stop_reason"], "error", "429 minute rate with check billing must still retry: {m7}");

        assert_eq!(server.count("/compat"), 10);
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 / others #11: HTTP 413 payload_too_large triggers offload_images downgrade in agent loop
/// and retries when images are present; fails immediately when no images exist
/// (Kimi `media-degrade.ts:1-80`).
#[tokio::test]
async fn payload_too_large_413_offloads_images_and_retries() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route(
            "/compat",
            vec![
                // 1) request_too_large byte limit 413 -> payload_too_large -> offload_images (Kimi errors.test.ts:433)
                Resp::status(
                    413,
                    r#"{"error":{"message":"request_too_large: Request exceeds the maximum allowed number of bytes"}}"#,
                ),
                Resp::sse(ok_sse.clone()),
                // 2) 413 with explicit token-overflow wording -> context_overflow -> compact (Kimi errors.test.ts:447)
                Resp::status(413, r#"{"error":{"message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#),
                Resp::sse(ok_sse),
                // 3) 413 with 0 images to offload -> error stands
                Resp::status(413, r#"{"error":{"message":"Request Entity Too Large"}}"#),
            ],
        );
        let h = provider_host(&mut env, &server, json!({"model": "deepseek/deepseek-chat"})).await;
        expose(&h);
        exec(
            &h,
            r#"OFFLOAD_CALLS = 0
            COMPACT_CALLS = 0
            K = C.cordis:get("compact")
            K.offload_images = function(_, opts)
                OFFLOAD_CALLS = OFFLOAD_CALLS + 1
                if OFFLOAD_CALLS == 1 then return 2 end
                return 0
            end
            K.run = function(_, opts)
                COMPACT_CALLS = COMPACT_CALLS + 1
                return true
            end"#,
        )
        .await;

        let ok = h.prompt("with images", json!({})).await.unwrap();
        assert_eq!(eval::<i64>(&h, "return OFFLOAD_CALLS").await, 1);
        assert_eq!(eval::<i64>(&h, "return COMPACT_CALLS").await, 0);
        assert_eq!(server.count("/compat"), 2, "413 request_too_large with offloaded images must retry: {ok}");

        let ok_token = h.prompt("token overflow 413", json!({})).await.unwrap();
        assert_eq!(
            eval::<i64>(&h, "return COMPACT_CALLS").await,
            1,
            "token-overflow 413 must trigger compaction: {ok_token}"
        );
        assert_eq!(eval::<i64>(&h, "return OFFLOAD_CALLS").await, 1, "token-overflow 413 must not call offload_images");
        assert_eq!(server.count("/compat"), 4, "token-overflow 413 must retry after compaction");

        // Third turn: no images left to offload (offload_images returns 0) -> error stands
        let err = h.prompt("no images", json!({})).await.unwrap();
        assert!(err.to_string().contains("413") || err.to_string().contains("too large"), "{err}");
        assert_eq!(server.count("/compat"), 5, "413 with 0 offloaded images must not retry");
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 / magpie #7: Empty response with stop_reason == "length" (thinking exhausted
/// max_tokens) must NOT be retried with the same parameters (magpie `fallback.go:2351-2358`).
#[tokio::test]
async fn thinking_exhaustion_empty_length_response_does_not_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let empty_length = compat_events(&[
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"thinking forever..."},"finish_reason":"length"}]}),
        ]);
        server.route("/compat", vec![Resp::sse(empty_length)]);
        let h = provider_host(&mut env, &server, json!({
            "providers": { "llm": { "retries": 2, "retry_base_ms": 1, "retry_max_ms": 2 } }
        })).await;

        let msg = stream(&h, "deepseek/deepseek-reasoner").await;
        assert_eq!(msg["stop_reason"], "error", "{msg}");
        assert_ne!(msg["error_kind"], "server", "thinking exhaustion must not be classified as retryable server: {msg}");
        assert_eq!(server.count("/compat"), 1, "empty length response must not retry with same max_tokens");
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 / others #15: HTTP errors extract and surface server request-id / trace-id headers
/// (Kimi `errors.test.ts:200-297`, `openai-quota-error.ts`).
#[tokio::test]
async fn http_errors_preserve_server_request_id() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                Resp::status(400, r#"{"error":{"message":"bad param"}}"#).header("x-request-id", "req-abc-123"),
                Resp::status(400, r#"{"error":{"message":"bad param"}}"#).header("x-trace-id", "trace-xyz-789"),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;

        let m1 = stream(&h, "deepseek/deepseek-chat").await;
        assert!(m1["error"].as_str().unwrap().contains("req-abc-123"), "x-request-id must appear in error: {m1}");

        let m2 = stream(&h, "deepseek/deepseek-chat").await;
        assert!(m2["error"].as_str().unwrap().contains("trace-xyz-789"), "x-trace-id must appear in error: {m2}");

        let rid: Option<String> = eval(
            &h,
            r#"local e = LLM:http_error("Anthropic", { status = 400, headers = { ["request-id"] = "req-anth-42" }, text = function() return '{"error":{"message":"bad"}}' end })
               return e.request_id"#,
        ).await;
        assert_eq!(rid.as_deref(), Some("req-anth-42"));
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 review #1: Minute rate limit 429 ("Token usage per minute exceeds the limit of 10000")
/// must retry as rate_limit and succeed WITHOUT triggering agent compaction.
#[tokio::test]
async fn minute_rate_limit_429_retries_without_compaction() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let ok_sse = compat_events(&[json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})]);
        server.route(
            "/compat",
            vec![
                Resp::status(429, r#"{"error":{"message":"Token usage per minute exceeds the limit of 10000"}}"#)
                    .header("retry-after", "0"),
                Resp::sse(ok_sse),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "model": "deepseek/deepseek-chat",
                "providers": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 2 } }
            }),
        )
        .await;
        expose(&h);
        exec(
            &h,
            r#"COMPACTED = 0
            K = C.cordis:get("compact")
            K.run = function(_, opts) COMPACTED = COMPACTED + 1 return true end"#,
        )
        .await;

        let result = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(
            eval::<i64>(&h, "return COMPACTED").await,
            0,
            "429 minute rate limit must not trigger compaction: {result}"
        );
        assert_eq!(server.count("/compat"), 2, "429 minute rate limit must retry and succeed: {result}");
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 review #4: OpenAI Responses route (HTTP and in-stream error paths) wires
/// parse_reply_left and retries with max_output_tokens = remaining room.
#[tokio::test]
async fn responses_route_retries_with_remaining_reply_room() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let err_msg = "This model's maximum context length is 100000 tokens. However, you requested 120000 tokens (80000 in the messages, 40000 in the completion).";
        let stream_err = format!(
            "event: response.failed\ndata: {}\n\n",
            json!({
                "type": "response.failed",
                "response": { "error": { "message": err_msg, "code": "context_length_exceeded" } }
            })
        );
        server.route(
            "/openai",
            vec![
                Resp::status(400, json!({"error": {"message": err_msg, "code": "invalid_request_error"}}).to_string()),
                Resp::sse(fixture("openai-responses.sse")),
                Resp::sse(stream_err),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;

        let m_http = stream(&h, "openai/gpt-6.1-terra").await;
        assert_ne!(m_http["stop_reason"], "error", "Responses HTTP 400 with reply_left must retry: {m_http}");
        let reqs = server.requests();
        let body2: Value = serde_json::from_str(&reqs[1].body).unwrap();
        assert_eq!(body2["max_output_tokens"], 20000, "second Responses request must set max_output_tokens = 20000");

        let m_stream = stream(&h, "openai/gpt-6.1-terra").await;
        assert_ne!(m_stream["stop_reason"], "error", "Responses in-stream error with reply_left must retry: {m_stream}");
        let reqs = server.requests();
        let body4: Value = serde_json::from_str(&reqs[3].body).unwrap();
        assert_eq!(body4["max_output_tokens"], 20000, "fourth Responses request must set max_output_tokens = 20000");
        assert_eq!(server.count("/openai"), 4);
        h.shutdown().await;
    })
    .await
}

/// PROV-E1 review #6: Budget-adjusted reply_left retry must run on_attempt (stopping on
/// persistence failure) and emit llm/retry with reset = true when partial output was streamed.
#[tokio::test]
async fn budget_adjusted_retry_runs_on_attempt_and_emits_retry_reset() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let err_msg = "This model's maximum context length is 100000 tokens. However, you requested 120000 tokens (80000 in the messages, 40000 in the completion).";
        let partial_then_err = format!(
            "data: {}\n\ndata: {}\n\n",
            json!({"choices":[{"index":0,"delta":{"content":"partial "}}]}),
            json!({"error":{"message": err_msg, "code": "invalid_request_error"}})
        );
        server.route(
            "/compat",
            vec![
                // Case 1: on_attempt fails -> no second call
                Resp::status(400, json!({"error": {"message": err_msg}}).to_string()),
                // Case 2: partial output then error -> on_attempt succeeds, llm/retry emitted with reset=true
                Resp::sse(partial_then_err),
                Resp::sse(fixture("openai-compat.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        expose(&h);

        // Case 1: on_attempt returns false -> must fail with kind="persist" and NOT make a 2nd request
        let m_persist: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            h.lua()
                .load(
                    r#"local m = LLM:resolve("deepseek/deepseek-reasoner")
                    ON_ATTEMPT_CALLS = 0
                    return LLM:stream({
                        model = m,
                        messages = {{ role = "user", content = {{ { type = "text", text = "hi" } }} }},
                        on_attempt = function() ON_ATTEMPT_CALLS = ON_ATTEMPT_CALLS + 1 return false end,
                    })"#,
                )
                .call_async::<mlua::Value>(())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(m_persist["error_kind"], "persist", "on_attempt failure must surface as persist: {m_persist}");
        assert_eq!(eval::<i64>(&h, "return ON_ATTEMPT_CALLS").await, 1);
        assert_eq!(server.count("/compat"), 1, "on_attempt failure must prevent second provider call");

        // Case 2: partial output before error -> llm/retry emitted with reset = true
        let m_reset: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            h.lua()
                .load(
                    r#"local m = LLM:resolve("deepseek/deepseek-reasoner")
                    RETRY_EVENTS = {}
                    ON_ATTEMPT_CALLS = 0
                    C.cordis:on("llm/retry", function(ev) table.insert(RETRY_EVENTS, ev) end)
                    return LLM:stream({
                        model = m,
                        messages = {{ role = "user", content = {{ { type = "text", text = "hi" } }} }},
                        on_attempt = function() ON_ATTEMPT_CALLS = ON_ATTEMPT_CALLS + 1 return true end,
                    })"#,
                )
                .call_async::<mlua::Value>(())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_ne!(m_reset["stop_reason"], "error", "partial+error with reply_left must retry and succeed: {m_reset}");
        assert_eq!(eval::<i64>(&h, "return ON_ATTEMPT_CALLS").await, 1);
        assert_eq!(eval::<i64>(&h, "return #RETRY_EVENTS").await, 1);
        assert!(eval::<bool>(&h, "return RETRY_EVENTS[1].reset == true").await);
        assert_eq!(server.count("/compat"), 3);
        h.shutdown().await;
    })
    .await
}

/// b47 review #1: reply_left retry must respect the `retries` budget (retries = 0 sends no 2nd request).
#[tokio::test]
async fn reply_left_retry_respects_retries_zero() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let err_msg = "This model's maximum context length is 100000 tokens. However, you requested 120000 tokens (80000 in the messages, 40000 in the completion).";
        server.route(
            "/openai",
            vec![
                Resp::status(400, json!({"error": {"message": err_msg, "code": "invalid_request_error"}}).to_string()),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;
        let m = stream(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(m["stop_reason"], "error", "retries = 0 must not retry on reply_left: {m}");
        assert_eq!(m["error_kind"], "context_overflow", "must fall through to context_overflow: {m}");
        assert_eq!(server.count("/openai"), 1, "retries = 0 must make exactly 1 request");
        h.shutdown().await;
    })
    .await
}

/// b47 review #2: Responses route with drop_fields containing max_output_tokens skips reply_left retry.
#[tokio::test]
async fn responses_drop_fields_skips_reply_left_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENCODE_API_KEY", "test-opencode");
        let server = MockServer::start().await;
        let err_msg = "This model's maximum context length is 100000 tokens. However, you requested 120000 tokens (80000 in the messages, 40000 in the completion).";
        server.route(
            "/openai",
            vec![
                Resp::status(400, json!({"error": {"message": err_msg, "code": "invalid_request_error"}}).to_string()),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "provider-opencode-go": {
                        "base_url": format!("{}/openai", server.base),
                        "routes": {
                            "responses": {
                                "drop_fields": ["max_output_tokens"]
                            }
                        }
                    }
                }
            }),
        )
        .await;
        let m = stream(&h, "opencode-go/glm-5.3-flash").await;
        assert_eq!(m["stop_reason"], "error", "drop_fields=max_output_tokens must not retry on reply_left: {m}");
        assert_eq!(m["error_kind"], "context_overflow", "must fall through to context_overflow: {m}");
        assert_eq!(server.count("/openai"), 1, "must make exactly 1 request when max_output_tokens is dropped");
        h.shutdown().await;
    })
    .await
}

/// Anthropic `stop_reason: "sensitive"` with empty content must map to `stop_reason: "filtered"`
/// (never retried as a server error) and preserve `raw_stop_reason: "sensitive"`.
#[tokio::test]
async fn anthropic_sensitive_stop_reason_is_non_retryable_filtered_and_preserves_raw() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sensitive_sse = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sensitive\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"sensitive\"},\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";
        server.route("/anthropic", vec![Resp::sse(sensitive_sse), Resp::sse(sensitive_sse)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 2 } } })).await;

        let m = ask(&h, "anthropic/claude-sonnet-5-5").await;
        assert_eq!(m["stop_reason"], "filtered", "{m}");
        assert_eq!(m["raw_stop_reason"], "sensitive", "{m}");
        assert!(m["error"].as_str().is_some_and(|e| e.contains("sensitive")), "{m}");
        assert_eq!(server.count("/anthropic"), 1, "sensitive stop_reason must not be retried: {m}");

        h.shutdown().await;
    })
    .await
}

/// Real session persistence + index scan for an Anthropic `stop_reason: "sensitive"` empty-content
/// refusal (Lua encodes `{}` as `"content":{}`): must neither fail `session.invalid_record` nor
/// drop the message/tokens from `index::scan`.
#[tokio::test]
async fn anthropic_sensitive_refusal_persists_and_scans_in_session() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sensitive_sse = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sensitive\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"sensitive\"},\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";
        server.route("/anthropic", vec![Resp::sse(sensitive_sse)]);
        env.set_var("ANTHROPIC_API_KEY", "test-anthropic");
        let h = env
            .host()
            .config(json!({
                "model": "anthropic/claude-sonnet-5-5",
                "plugins": {
                    "provider-anthropic": { "base_url": format!("{}/anthropic", server.base) },
                    "llm": { "retry_base_ms": 1 },
                },
            }))
            .build()
            .await;

        let res = h.prompt("hello", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(res["messages"][1]["stop_reason"], "filtered", "{res}");
        expose(&h);
        let (path, persist_err, indexed): (String, Option<String>, String) = eval(
            &h,
            r#"
            local rows = mare.store.index_read({ scope = 'all', kind = 'any', archived = 'any' })
            return S:info().path, A:persist_error(), mare.json.encode(rows)
            "#,
        )
        .await;
        assert!(persist_err.is_none(), "empty content refusal must not fail persistence: {persist_err:?}");
        let entries = mare_store::read_entries(std::path::Path::new(&path)).unwrap();
        let assistant = entries
            .iter()
            .find(|e| e["type"] == "message" && e["message"]["role"] == "assistant")
            .expect("assistant message must be persisted");
        assert_eq!(assistant["message"]["stop_reason"], "filtered");
        assert_eq!(assistant["message"]["raw_stop_reason"], "sensitive");
        let (rows, total) = mare_store::index::scan_list(
            std::path::Path::new(&path).parent().unwrap().parent().unwrap(),
            &mare_store::index::Query { kinds: mare_store::index::Kinds::Any, ..Default::default() },
        )
        .unwrap();
        assert_eq!(total, 1, "{indexed}");
        let row = &rows[0];
        assert_eq!(row.message_count, 2, "user + filtered assistant must both be scanned: {indexed}");
        assert_eq!(row.tokens_in, 12);
        assert_eq!(row.tokens_out, 0);

        h.shutdown().await;
    })
    .await
}

/// OpenAI Responses `response.failed` with `error.code = "model_not_found"` and no `message`
/// must preserve the code in `error` and classify as non-retryable `error_kind = "model_not_found"`.
#[tokio::test]
async fn openai_responses_model_not_found_preserves_code_and_kind() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sse = "event: response.failed\n\
data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"model_not_found\"}}}\n\n";
        server.route("/openai", vec![Resp::sse(sse), Resp::sse(sse)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 2 } } })).await;

        let m = ask(&h, "openai/gpt-6.1-terra").await;
        assert_eq!(m["stop_reason"], "error", "{m}");
        assert_eq!(m["error_kind"], "model_not_found", "{m}");
        assert!(m["error"].as_str().is_some_and(|e| e.contains("model_not_found")), "{m}");
        assert_eq!(server.count("/openai"), 1, "model_not_found must not be retried: {m}");

        h.shutdown().await;
    })
    .await
}
