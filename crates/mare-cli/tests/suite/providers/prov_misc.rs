//! PROV-MISC:
//! 1. fallback_worthy covers rate_limit/5xx after retries exhausted and plan-refusal 400/403 errors (SPEC §3.3.2).
//! 2. Gemini converts non-whitelisted image MIMEs (e.g. gif, application/octet-stream) to PNG or degrades undecodable images to text notes.
//!
//! References:
//! - magpie internal/gateway/fallback.go:2039-2086
//! - magpie internal/gateway/gemini_media.go:19-52

use super::*;

#[tokio::test]
async fn fallback_triggers_on_exhausted_rate_limit_5xx_and_plan_refusal() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                // 1. rate_limit (429) retries=0 exhausted -> fallback
                Resp::status(429, r#"{"error":{"message":"rate limit exceeded"}}"#),
                // 2. server (500) retries=0 exhausted -> fallback
                Resp::status(500, r#"{"error":{"message":"internal server error"}}"#),
                // 3. plan refusal (403) -> fallback
                Resp::status(403, r#"{"error":{"message":"model is not available in the current token plan"}}"#),
                // 4. ordinary invalid (400) -> must NOT fallback
                Resp::status(400, r#"{"error":{"message":"invalid parameter temperature"}}"#),
            ],
        );
        server.route(
            "/anthropic",
            vec![
                Resp::sse(fixture("anthropic-text.sse")),
                Resp::sse(fixture("anthropic-text.sse")),
                Resp::sse(fixture("anthropic-text.sse")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": ["anthropic/claude-sonnet-5-5"],
                "plugins": { "llm": { "retries": 0 } }
            }),
        )
        .await;

        let probe = r#"
local m = assert(LLM:resolve("deepseek/deepseek-chat"))
return LLM:stream({
    model = m,
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
}, function() end)
"#;

        for label in ["rate_limit", "5xx_server", "plan_refusal"] {
            let v: mlua::Value = h.lua().load(probe).eval_async().await.unwrap();
            let msg = mare_shared::lua::lua_to_json(h.lua(), v).unwrap();
            assert!(msg.get("error").is_none_or(Value::is_null), "{label}: expected fallback success, got {msg}");
            assert_eq!(msg["fallback_from"], json!("deepseek/deepseek-chat"), "{label}: {msg}");
        }

        // Ordinary 400 invalid must NOT trigger fallback
        let v: mlua::Value = h.lua().load(probe).eval_async().await.unwrap();
        let msg = mare_shared::lua::lua_to_json(h.lua(), v).unwrap();
        assert_eq!(msg["stop_reason"], json!("error"), "{msg}");
        assert!(msg.get("fallback_from").is_none_or(Value::is_null), "{msg}");
        assert_eq!(server.count("/anthropic"), 3);

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn google_converts_non_whitelisted_image_mimes_and_degrades_undecodable_images() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/google", vec![Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        // 1x1 transparent GIF (base64)
        const GIF_1X1: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
        // 1x1 PNG (base64)
        const PNG_1X1: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        // Undecodable SVG bytes (base64)
        const SVG_B64: &str = "PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciPjwvc3ZnPg==";

        let script = format!(
            r#"
local m = assert(LLM:resolve("google/gemini-2.5-flash"))
local msg = LLM:stream({{
    model = m,
    messages = {{
        {{
            role = "user",
            content = {{
                {{ type = "image", mime = "image/gif", data = "{GIF_1X1}" }},
                {{ type = "image", mime = "application/octet-stream", data = "{PNG_1X1}" }},
                {{ type = "image", mime = "image/svg+xml", data = "{SVG_B64}" }},
                {{ type = "image", mime = "image/jpeg; charset=binary", data = "{PNG_1X1}" }},
            }},
        }},
    }},
}}, function() end)
assert(msg and not msg.error, tostring(msg and msg.error))
"#
        );
        h.lua().load(&script).exec_async().await.unwrap();

        let body = server.requests().pop().unwrap().json();
        let parts = body["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 4, "{parts:?}");
        // gif -> image/png
        assert_eq!(parts[0]["inlineData"]["mimeType"], json!("image/png"));
        assert_ne!(parts[0]["inlineData"]["data"], json!(GIF_1X1));
        // application/octet-stream -> image/png
        assert_eq!(parts[1]["inlineData"]["mimeType"], json!("image/png"));
        // undecodable svg -> text placeholder (never poisons history with invalid inlineData)
        assert!(parts[2].get("inlineData").is_none());
        assert!(parts[2]["text"].as_str().unwrap().contains("image/svg+xml"), "{}", parts[2]);
        // whitelisted mime with parameter normalized
        assert_eq!(parts[3]["inlineData"]["mimeType"], json!("image/jpeg"));

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn fallback_emits_reset_after_partial_stream_before_5xx() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        // Primary model streams partial text then emits an internal server error mid-stream (5xx).
        let partial_then_err = format!(
            "data: {}\n\ndata: {}\n\n",
            compat_text("HALF-PRIMARY-"),
            json!({"error":{"message":"upstream server error","type":"server_error","code":"internal_error"}}),
        );
        server.route("/compat", vec![Resp::sse(partial_then_err)]);
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": ["anthropic/claude-sonnet-5-5"],
                "plugins": { "llm": { "retries": 0 } }
            }),
        )
        .await;
        expose(&h);

        let v: mlua::Value = h
            .lua()
            .load(
                r#"
                local resets = {}
                C.cordis:on("llm/retry", function(ev)
                    resets[#resets + 1] = ev.reset == true
                end)
                local m = assert(LLM:resolve("deepseek/deepseek-chat"))
                local msg = LLM:stream({
                    model = m,
                    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
                }, function() end)
                return { msg = msg, resets = resets }
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        let out = mare_shared::lua::lua_to_json(h.lua(), v).unwrap();
        assert_eq!(out["msg"]["fallback_from"], json!("deepseek/deepseek-chat"), "{out}");
        assert_eq!(out["resets"], json!([true]), "must emit llm/retry reset=true before fallback: {out}");
        assert_eq!(text_of(&out["msg"]), "All done.", "{out}");

        h.shutdown().await;
    })
    .await;
}
